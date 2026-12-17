//! The GitHub provider's writes (FORGE-2): REST paths, request bodies, and the reads a write
//! needs to answer. The once-only record around each (lease, intent, read-back) is the
//! caller's; the provider only makes the result true or says why not. Every commit ID it
//! returns was checked to be 40 hex digits before anything was done with it.

use chrono::Duration;
use hgl_ai_proto::{check_branch, check_head};
use serde_json::{Value, json};

use super::{GithubForge, parse_pull_review, resp};
use crate::exec::{self, Gh};
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, CreatedIssue, Fence, Forge, ForgeWrite,
    GitlinkCommit, NewIssue, NewPullRequest, OpenedPullRequest, PostedComment, PublishedBranch,
    Rerun, ReviewSubmission, ReviewVerdict, ThreadReply, ThreadResolution,
};

use crate::{Error, Result, invalid, short};

const RESOLVE_THREAD: &str = "mutation ResolveThread($threadId: ID!) {
  resolveReviewThread(input: {threadId: $threadId}) { thread { id isResolved } }
}";

fn throttled_comment(out: &exec::Output) -> bool {
    let reply = crate::forge::http::Reply::from_included(&out.stdout);
    reply.header("x-ratelimit-remaining") == Some("0")
        || reply.header("retry-after").is_some()
        || exec::is_rate_limit_text(&reply.body)
        || exec::is_rate_limit_text(&out.stderr)
}

/// The first twelve characters of a commit ID, for a temporary branch name.
fn short12(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// A label name that is one safe path segment: no separator, query, fragment or escape.
fn label_segment(label: &str) -> Result<&str> {
    if label.is_empty()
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

fn commit_id<'v>(what: &str, v: Option<&'v str>) -> Result<&'v str> {
    v.filter(|sha| check_head(sha).is_ok())
        .ok_or_else(|| resp(what, "malformed commit ID"))
}

fn input_head(head: &str) -> Result<()> {
    check_head(head).map_err(|_| invalid("invalid commit ID"))
}

fn input_branch(branch: &str) -> Result<()> {
    check_branch(branch).map_err(|_| invalid("invalid branch name"))
}

/// The commit a ref names, if the branch exists.
fn tip_of(value: &Value) -> Option<String> {
    value
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .map(String::from)
        .filter(|t| check_head(t).is_ok())
}

/// The operation key's marker line, which a retry finds again.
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

impl<G: Gh> GithubForge<'_, G> {
    pub(super) async fn write_json(
        &self,
        method: &str,
        relative: &str,
        body: &Value,
    ) -> Result<Value> {
        let scoped = self.scoped_gh();
        exec::write_json(&scoped, method, &self.endpoint(relative), body).await
    }

    /// The review thread `thread` on this pull request: whether it is resolved and its opening
    /// comment's REST ID. Another pull request's thread is not found.
    async fn find_thread(
        &self,
        repo: &str,
        number: u64,
        thread: &str,
    ) -> Result<Option<(bool, Option<u64>)>> {
        let threads = self.review_threads(repo, number).await?;
        Ok(threads.iter().find(|t| t.id == thread).map(|t| {
            let comment = t
                .first_comment
                .as_ref()
                .and_then(|c| c.discussion_url.as_deref())
                .and_then(|url| url.rsplit_once("#discussion_r"))
                .and_then(|(_, id)| id.parse::<u64>().ok())
                .filter(|id| *id != 0);
            (t.resolved, comment)
        }))
    }

    /// A thread write is complete only at the head checked before it. GitHub cannot combine
    /// the write and this read, so a move between them is an error that retains the write.
    async fn check_thread_head_after(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        operation: &'static str,
    ) -> Result<()> {
        let current = self.fetch_pr(repo, number).await?;
        if current.head != expected_head {
            return Err(Error::ThreadWriteHeadMoved {
                operation,
                head: current.head,
            });
        }
        Ok(())
    }

    /// The tip of `branch` when it is the commit a sync would make now: one commit on `main`
    /// (its only parent), changing only the gitlinks, each at the commit wanted. Anything
    /// else (no branch, another parent, other files, another pin) is `None`. Tree equality
    /// covers every added, modified and deleted path, including rename sources.
    async fn made_before(
        &self,
        full: &str,
        branch: &str,
        main: &str,
        tree: &str,
    ) -> Result<Option<String>> {
        let tip = match self
            .get(&format!("repos/{full}/git/ref/heads/{branch}"))
            .await
        {
            Ok(v) => tip_of(&v),
            Err(e) if exec::is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(tip) = tip else { return Ok(None) };
        let c = self.get(&format!("repos/{full}/git/commits/{tip}")).await?;
        let one_parent = c.get("parents").and_then(Value::as_array).is_some_and(|parents| {
            matches!(parents.as_slice(), [p] if p.get("sha").and_then(Value::as_str) == Some(main))
        });
        let same_tree = c.pointer("/tree/sha").and_then(Value::as_str) == Some(tree);
        Ok((one_parent && same_tree).then_some(tip))
    }

    /// Point `refs/heads/<branch>` at `sha`: a branch left by an earlier attempt is moved
    /// there only as a fast-forward, never forced, so an older sync cannot replace a newer
    /// tip (r5's finding 7 on #257); one that does not fast-forward (another sync moved it,
    /// or a closed attempt's) is refused, to be assessed again by the next sync. Else it is
    /// made. The fence is checked right before the ref is written.
    async fn point_branch(
        &self,
        full: &str,
        branch: &str,
        sha: &str,
        fence: &Fence<'_>,
    ) -> Result<()> {
        match self
            .get(&format!("repos/{full}/git/ref/heads/{branch}"))
            .await
        {
            Ok(_) => {
                fence.check("moving the branch").await?;
                match self
                    .write_json(
                        "PATCH",
                        &format!("repos/{full}/git/refs/heads/{branch}"),
                        &json!({"sha": sha, "force": false}),
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(e) if crate::guard::stopped(&e) => return Err(e),
                    Err(e) if exec::http_status(&e.to_string()) == Some(422) => {
                        return Err(invalid(format!(
                            "{full} branch {branch} does not fast-forward to {} (another sync's, or an earlier attempt's); not overwritten: delete it or land its pull request, then sync again ({e})",
                            short(sha)
                        )));
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) if exec::is_not_found(&e) => {
                fence.check("making the branch").await?;
                self.write_json(
                    "POST",
                    &format!("repos/{full}/git/refs"),
                    &json!({"ref": format!("refs/heads/{branch}"), "sha": sha}),
                )
                .await?;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// The temporary branch a merge of `merge.commit` into `merge.branch` at `expected_head`
    /// is made on. Its name carries the destination, so two destinations merging the same pair
    /// never share one; a retry of the same operation finds the same name.
    pub fn merge_temp_branch(merge: &BranchMerge) -> String {
        use sha2::{Digest, Sha256};
        let destination = hex::encode(Sha256::digest(merge.branch.as_bytes()));
        format!(
            "hgl-merge/{}-{}-{}",
            &destination[..10],
            short12(&merge.expected_head),
            short12(&merge.commit)
        )
    }

    /// The HTTPS remote of `repo`, bound to the resolved origin, owner and repository as a
    /// release tag push is: a branch update never goes to another host, owner or repository
    /// than the one the profile names.
    pub fn git_url(&self, repo: &str) -> Result<String> {
        let mut resolved = self.resolved.clone();
        resolved.repo = repo.to_owned();
        resolved.clone_url = String::new();
        super::git::resolved_git_url(&resolved)
    }

    /// Whether the temporary branch `temp` is this operation's: it holds the expected head
    /// (made, not yet merged on) or a merge of exactly the expected head and the commit.
    /// `None` when there is no such branch.
    async fn temp_branch_ours(
        &self,
        repo: &str,
        full: &str,
        temp: &str,
        merge: &BranchMerge,
    ) -> Result<Option<(bool, String)>> {
        let tip = match self
            .get(&format!("repos/{full}/git/ref/heads/{temp}"))
            .await
        {
            Ok(v) => tip_of(&v).ok_or_else(|| resp("branch", "malformed branch head"))?,
            Err(e) if exec::is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let ours = tip == merge.expected_head
            || self.commit_parents(repo, &tip).await?
                == [merge.expected_head.clone(), merge.commit.clone()];
        Ok(Some((ours, tip)))
    }

    /// Remove the temporary branch if it is this operation's, and only while it still holds
    /// the commit it was seen to hold: the removal is a push that names that commit, which the
    /// forge checks, so a branch that was replaced between the read and the removal survives.
    /// One that holds anything else is left alone: the name is ours by construction, not by
    /// what it holds.
    async fn release_temp_branch(
        &self,
        repo: &str,
        full: &str,
        temp: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<()> {
        let Some((true, seen)) = self.temp_branch_ours(repo, full, temp, merge).await? else {
            return Ok(());
        };
        fence.check("removing the temporary branch").await?;
        let url = self.git_url(repo)?;
        self.scoped_gh()
            .update_branch_if(
                &exec::BranchUpdate {
                    url: &url,
                    branch: temp,
                    commit: None,
                    expected: &seen,
                    token: self.read_token.as_deref(),
                },
                fence.guards(),
            )
            .await?;
        Ok(())
    }

    /// [`Self::release_temp_branch`] after a merge, whose own result it must not change.
    async fn release_temp_branch_quietly(
        &self,
        repo: &str,
        full: &str,
        temp: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) {
        if let Err(e) = self
            .release_temp_branch(repo, full, temp, merge, fence)
            .await
        {
            tracing::warn!("{repo}: could not remove the temporary merge branch: {e}");
        }
    }

    /// The merge of [`ForgeWrite::merge_into_branch`] on the temporary branch `temp`, and the
    /// conditional update of the destination to its result. The second value is whether the
    /// temporary branch is this operation's to remove (made or adopted here).
    async fn merge_on(
        &self,
        repo: &str,
        full: &str,
        merge: &BranchMerge,
        temp: &str,
        fence: &Fence<'_>,
    ) -> (Result<BranchMergeOutcome>, bool) {
        let mut owned = false;
        let result = async {
            let refs = format!("repos/{full}/git/refs");
            let start = json!({"ref": format!("refs/heads/{temp}"), "sha": merge.expected_head});
            fence.check("making the temporary branch").await?;
            let merged_before = match self.write_json("POST", &refs, &start).await {
                Ok(_) => {
                    owned = true;
                    None
                }
                Err(e) if crate::guard::stopped(&e) => return Err(e),
                Err(e) if exec::http_status(&e.to_string()) == Some(422) => {
                    // Left by an attempt of this very operation that stopped: adopted as it
                    // is. Anything else under this name is not ours and is left alone.
                    match self.temp_branch_ours(repo, full, temp, merge).await? {
                        Some((true, tip)) => {
                            owned = true;
                            (tip != merge.expected_head).then_some(tip)
                        }
                        _ => return Err(resp("merge", "the temporary branch is not ours")),
                    }
                }
                Err(e) => return Err(e),
            };
            let sha = match merged_before {
                Some(done) => done,
                None => {
                    fence.check("merging on the temporary branch").await?;
                    let scoped = self.scoped_gh();
                    let path = self.endpoint(&format!("repos/{full}/merges"));
                    let body = json!({
                        "base": temp,
                        "head": merge.commit,
                        "commit_message": merge.message,
                    });
                    let (out, shown) = exec::send_json(&scoped, "POST", &path, &body).await?;
                    // 204 (already contained) and 404, 409, 422 (a conflict, or a commit that
                    // is gone) are the forge's refusal; nothing was changed on the destination.
                    let refused = (out.ok && out.stdout.trim().is_empty())
                        || (!out.ok
                            && ["HTTP 404", "HTTP 409", "HTTP 422"]
                                .iter()
                                .any(|status| out.stderr.contains(status)));
                    if !out.ok && !refused {
                        return Err(exec::failure(shown, &out));
                    }
                    if refused {
                        return Ok(BranchMergeOutcome::Refused);
                    }
                    let made: Value = serde_json::from_str(&out.stdout)
                        .map_err(|_| Error::Invalid("train merge response invalid".into()))?;
                    let sha = commit_id("merge", made.get("sha").and_then(Value::as_str))
                        .map_err(|_| Error::Invalid("train merge did not return a commit".into()))?
                        .to_owned();
                    let parents = super::parse_commit_parents(&made, "merge")?;
                    if parents != [merge.expected_head.clone(), merge.commit.clone()] {
                        return Err(resp(
                            "merge",
                            "not a merge of the expected head and the commit",
                        ));
                    }
                    sha
                }
            };
            fence.check("moving the branch to the merge").await?;
            let url = self.git_url(repo)?;
            // The guards are checked again inside the push, after the commit was fetched.
            match self
                .scoped_gh()
                .update_branch_if(
                    &exec::BranchUpdate {
                        url: &url,
                        branch: &merge.branch,
                        commit: Some(&sha),
                        expected: &merge.expected_head,
                        token: self.read_token.as_deref(),
                    },
                    fence.guards(),
                )
                .await
            {
                Ok(exec::BranchUpdated::Done) => Ok(BranchMergeOutcome::Merged { commit: sha }),
                // Another writer already set the branch to this very merge: not this call's.
                Ok(exec::BranchUpdated::AlreadyThere) => Ok(BranchMergeOutcome::Moved),
                Err(e) if crate::guard::stopped(&e) => Err(e),
                // Not moved: the branch holds something else, or the push failed. Which one
                // is read now; only a branch that no longer holds the expected head is Moved.
                Err(e) => match self
                    .get(&format!("repos/{full}/git/ref/heads/{}", merge.branch))
                    .await
                    .ok()
                    .as_ref()
                    .and_then(tip_of)
                {
                    Some(tip) if tip != merge.expected_head => Ok(BranchMergeOutcome::Moved),
                    _ => Err(e),
                },
            }
        }
        .await;
        (result, owned)
    }
}

/// Whether a push to `url` reaches `own`, the profile's remote of repository `full`
/// (`owner/repo`): the origin (scheme and host) compared without case, as DNS is; the
/// installation path before `/owner/repo` exactly, as a case-sensitive proxy may route
/// paths differing only by case to different installations; and `owner/repo` without
/// case, as GitHub names them. A trailing `/` or `.git` is not significant.
fn same_remote(url: &str, own: &str, full: &str) -> bool {
    let bare = |u: &str| {
        let u = u.trim_end_matches('/');
        u.strip_suffix(".git").unwrap_or(u).to_owned()
    };
    let (url, own) = (bare(url), bare(own));
    let tail = format!("/{full}");
    let Some(origin) = exec::https_origin_of(&own) else {
        return false;
    };
    if url.len() != own.len() || own.len() < origin.len() + tail.len() {
        return false;
    }
    fn split(u: &str, origin: usize, tail: usize) -> Option<(&str, &str, &str)> {
        let installation = u.len() - tail;
        Some((
            u.get(..origin)?,
            u.get(origin..installation)?,
            u.get(installation..)?,
        ))
    }
    let split = |u| split(u, origin.len(), tail.len());
    match (split(&url), split(&own)) {
        (Some((uo, ui, ut)), Some((oo, oi, ot))) => {
            uo.eq_ignore_ascii_case(oo) && ui == oi && ut.eq_ignore_ascii_case(ot)
        }
        _ => false,
    }
}

impl<G: Gh> ForgeWrite for GithubForge<'_, G> {
    /// A push to the profile's own HTTPS remote of `repo` ([`GithubForge::git_url`]), as the
    /// repository's own credential, or else the executor's at the default API (where the API
    /// writes use the executor's too). An executor that permits no Git write refuses.
    fn push_credential(&self, repo: &str, url: &str) -> Result<Option<&str>> {
        if !same_remote(url, &self.git_url(repo)?, &self.full(repo)) {
            return Err(Error::Unsupported(
                "a Git push to another remote than the repository's own".into(),
            ));
        }
        let executor = self.gh.git_write_token()?;
        match self.read_token.as_deref() {
            Some(own) => Ok(Some(own)),
            None if self.resolved.is_default_github_api() => Ok(executor),
            None => Err(Error::Unsupported(
                "a Git push to a GitHub profile without its own credential".into(),
            )),
        }
    }

    async fn writer_login(&self) -> Result<String> {
        self.get("user").await?["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| resp("user", "no login"))
    }

    async fn finish_branch_merge(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<()> {
        input_head(&merge.expected_head)?;
        input_head(&merge.commit)?;
        input_branch(&merge.branch)?;
        let full = self.full(repo);
        let temp = Self::merge_temp_branch(merge);
        self.release_temp_branch(repo, &full, &temp, merge, fence)
            .await
    }

    /// The destination is updated by a push that names the head it must still hold, which the
    /// forge checks itself, so the merge is made on a temporary branch that starts at the
    /// expected head and the result is then pushed to the destination under that condition.
    /// A destination that moved at any point, including to an ancestor of the expected head or
    /// to the merged commit, is left as it is ([`Moved`]).
    ///
    /// [`Moved`]: BranchMergeOutcome::Moved
    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<BranchMergeOutcome> {
        input_head(&merge.expected_head)?;
        input_head(&merge.commit)?;
        input_branch(&merge.branch)?;
        let full = self.full(repo);
        let temp = Self::merge_temp_branch(merge);
        let tip = match self
            .get(&format!("repos/{full}/git/ref/heads/{}", merge.branch))
            .await
        {
            Ok(v) => tip_of(&v).ok_or_else(|| resp("branch", "malformed branch head"))?,
            Err(e) if exec::is_not_found(&e) => return Ok(BranchMergeOutcome::Refused),
            Err(e) => return Err(e),
        };
        if tip != merge.expected_head {
            // A replay after a crash that came after the destination was published finds the
            // destination moved and this operation's branch still there.
            self.release_temp_branch_quietly(repo, &full, &temp, merge, fence)
                .await;
            return Ok(BranchMergeOutcome::Moved);
        }
        let (result, made) = self.merge_on(repo, &full, merge, &temp, fence).await;
        if made {
            self.release_temp_branch_quietly(repo, &full, &temp, merge, fence)
                .await;
        }
        result
    }

    async fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        let path = self.endpoint(&format!(
            "repos/{}/issues/{number}/comments",
            self.full(repo)
        ));
        let mut args = exec::json_args("POST", &path);
        args.push("--include".into());
        let input = json!({"body": body}).to_string().into_bytes();
        let out = self.scoped_gh().exec(args, Some(input)).await?;
        let (headers, body) = crate::forge::http::split_included(&out.stdout);
        let status = headers
            .filter(|head| head.len() < out.stdout.len())
            .and_then(|head| head.lines().next())
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok());
        // Only the response status can establish a refusal. gh's error text includes
        // the response body, which may describe another request with another status.
        match status {
            Some(200 | 201) => {}
            None if out.ok && headers.is_none() => {}
            Some(403) if throttled_comment(&out) => {
                return Err(Error::RateLimited("comment (HTTP 403)".into()));
            }
            Some(status @ (401 | 403 | 404)) => {
                tracing::warn!("{repo}#{number}: the forge declined the comment (HTTP {status})");
                return Ok(CommentOutcome::Declined);
            }
            Some(429) => return Err(Error::RateLimited("comment (HTTP 429)".into())),
            Some(status) => return Err(resp("comment", &format!("HTTP {status}"))),
            None => return Err(resp("comment", "no HTTP response status")),
        }
        let posted: Value =
            serde_json::from_str(body).map_err(|_| resp("comment", "invalid response"))?;
        Ok(CommentOutcome::Posted(PostedComment {
            created_at: posted["created_at"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }))
    }

    async fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        label_segment(label)?;
        self.write_json(
            "POST",
            &format!("repos/{}/issues/{number}/labels", self.full(repo)),
            &json!({"labels": [label]}),
        )
        .await?;
        Ok(())
    }

    async fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        let label = label_segment(label)?;
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!(
            "repos/{}/issues/{number}/labels/{label}",
            self.full(repo)
        ));
        exec::write(&scoped, "DELETE", &path, &[]).await?;
        Ok(())
    }

    async fn repo_label_names(&self, repo: &str) -> Result<Vec<String>> {
        let pages = self
            .get_pages(&format!("repos/{}/labels?per_page=100", self.full(repo)))
            .await?;
        if !pages.iter().all(Value::is_array) {
            return Err(resp("labels", "malformed labels page"));
        }
        exec::flatten(pages)
            .into_iter()
            .map(|label| {
                label["name"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("invalid GitHub label response"))
            })
            .collect()
    }

    async fn rename_label(&self, repo: &str, from: &str, to: &str) -> Result<()> {
        let from = label_segment(from)?;
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!("repos/{}/labels/{from}", self.full(repo)));
        exec::write(&scoped, "PATCH", &path, &[("new_name", to)]).await?;
        Ok(())
    }

    async fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> Result<OpenedPullRequest> {
        input_branch(&request.branch)?;
        crate::forge::closing::warn_pr_open(
            &self.full(repo),
            self.branch_prefix.as_deref().unwrap_or(""),
            request,
        );
        let mut body = json!({
            "title": request.title,
            "body": request.body,
            "head": request.branch,
            "base": request.base,
        });
        if request.draft {
            body["draft"] = json!(true);
        }
        let made = self
            .write_json("POST", &format!("repos/{}/pulls", self.full(repo)), &body)
            .await?;
        let number = made
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(|| resp("pull request", "no pull request number"))?;
        let head = commit_id(
            "pull request",
            made.pointer("/head/sha").and_then(Value::as_str),
        )?
        .to_owned();
        if let Some(branch) = made.pointer("/head/ref").and_then(Value::as_str)
            && branch != request.branch
        {
            return Err(resp("pull request", "opened for another branch"));
        }
        Ok(OpenedPullRequest { number, head })
    }

    async fn retitle_pull_request(&self, repo: &str, number: u64, title: &str) -> Result<()> {
        crate::forge::closing::warn_pr_retitle(&self.full(repo), number, title);
        self.write_json(
            "PATCH",
            &format!("repos/{}/pulls/{number}", self.full(repo)),
            &json!({"title": title}),
        )
        .await?;
        Ok(())
    }

    async fn publish_gitlink_commit(
        &self,
        repo: &str,
        commit: &GitlinkCommit,
        fence: &Fence<'_>,
    ) -> Result<PublishedBranch> {
        input_head(&commit.main)?;
        input_branch(&commit.branch)?;
        for g in &commit.gitlinks {
            input_head(&g.commit)?;
        }
        let full = self.full(repo);
        let main = &commit.main;
        let parent = self
            .get(&format!("repos/{full}/git/commits/{main}"))
            .await?;
        let base_tree = parent
            .pointer("/tree/sha")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("no tree of main"))?;
        let entries: Vec<Value> = commit
            .gitlinks
            .iter()
            .map(|g| json!({"path": g.path, "mode": "160000", "type": "commit", "sha": g.commit}))
            .collect();
        fence.check("making the tree").await?;
        let tree = self
            .write_json(
                "POST",
                &format!("repos/{full}/git/trees"),
                &json!({"base_tree": base_tree, "tree": entries}),
            )
            .await?;
        let tree = tree
            .get("sha")
            .and_then(Value::as_str)
            .filter(|sha| check_head(sha).is_ok())
            .ok_or_else(|| invalid("invalid pin tree sha"))?;
        // A branch an earlier attempt made (its pull request not opened): reused when its
        // tip is the commit this would make (r5's F7 at b8b0ef2b on #257).
        if let Some(tip) = self.made_before(&full, &commit.branch, main, tree).await? {
            return Ok(PublishedBranch {
                head: tip,
                reused: true,
            });
        }
        fence.check("making the commit").await?;
        let made = self
            .write_json(
                "POST",
                &format!("repos/{full}/git/commits"),
                &json!({"message": commit.message, "tree": tree, "parents": [main]}),
            )
            .await?;
        let sha = commit_id("commit", made.get("sha").and_then(Value::as_str))
            .map_err(|_| invalid("no commit sha"))?
            .to_owned();
        self.point_branch(&full, &commit.branch, &sha, fence)
            .await?;
        Ok(PublishedBranch {
            head: sha,
            reused: false,
        })
    }

    async fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        input_head(expected_head)?;
        let current = self.fetch_pr(repo, number).await?;
        if current.head != expected_head {
            return Ok(ThreadResolution::HeadMoved { head: current.head });
        }
        let Some((resolved, _)) = self.find_thread(repo, number, thread).await? else {
            return Ok(ThreadResolution::NotFound);
        };
        if resolved {
            return Ok(ThreadResolution::AlreadyResolved);
        }
        fence.check("resolving the review thread").await?;
        let scoped = self.scoped_gh();
        let endpoint = self.graphql_endpoint()?;
        let answer = exec::write(
            &scoped,
            "POST",
            endpoint.as_str(),
            &[("query", RESOLVE_THREAD), ("threadId", thread)],
        )
        .await?;
        if answer.get("errors").is_some()
            || answer
                .pointer("/data/resolveReviewThread/thread/isResolved")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Err(resp("resolve review thread", "the thread is not resolved"));
        }
        self.check_thread_head_after(repo, number, expected_head, "resolve_review_thread")
            .await?;
        Ok(ThreadResolution::Resolved)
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
        let current = self.fetch_pr(repo, number).await?;
        if current.head != expected_head {
            return Ok(ThreadReply::HeadMoved { head: current.head });
        }
        let comment = match self.find_thread(repo, number, thread).await? {
            None => return Ok(ThreadReply::NotFound),
            Some((_, Some(comment))) => comment,
            Some((_, None)) => {
                return Err(resp("review threads", "thread without an opening comment"));
            }
        };
        fence.check("replying on the review thread").await?;
        let posted = self
            .write_json(
                "POST",
                &format!(
                    "repos/{}/pulls/{number}/comments/{comment}/replies",
                    self.full(repo)
                ),
                &json!({"body": reply.body}),
            )
            .await?;
        self.check_thread_head_after(repo, number, expected_head, "reply_to_review_thread")
            .await?;
        Ok(ThreadReply::Posted(PostedComment {
            created_at: posted["created_at"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }))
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
        let current = self.fetch_pr(repo, number).await?;
        if current.head != expected_head {
            return Ok(ReviewSubmission::HeadMoved { head: current.head });
        }
        let event = match verdict {
            ReviewVerdict::Approve => "APPROVE",
            ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
            ReviewVerdict::Comment => "COMMENT",
        };
        fence.check("submitting the review").await?;
        let made = self
            .write_json(
                "POST",
                &format!("repos/{}/pulls/{number}/reviews", self.full(repo)),
                &json!({"commit_id": expected_head, "event": event, "body": body}),
            )
            .await?;
        let review = parse_pull_review(&made);
        if review.id == 0 || review.commit.as_deref() != Some(expected_head) {
            return Err(resp("review", "recorded on another commit"));
        }
        // What was recorded is what was asked for, by the state the forge reports: an approval
        // is not a request for changes, and a pending review is not a published comment.
        let recorded = matches!(
            (verdict, made.get("state").and_then(Value::as_str)),
            (ReviewVerdict::Approve, Some("APPROVED"))
                | (ReviewVerdict::RequestChanges, Some("CHANGES_REQUESTED"))
                | (ReviewVerdict::Comment, Some("COMMENTED"))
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
        let full = self.full(repo);
        // An issue updated since a little before the first attempt: complete, whatever the
        // clocks say about when it was made.
        let since = (issue.first_attempt - Duration::minutes(10))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let pages = self
            .get_pages(&format!(
                "repos/{full}/issues?state=all&since={since}&per_page=100"
            ))
            .await?;
        if !pages.iter().all(Value::is_array) {
            return Err(resp("issues", "malformed issues page"));
        }
        // An earlier attempt's issue is one this provider's writer made, carrying the
        // operation's marker on a line of its own: not a quotation of it by someone else.
        let writer = self.writer_login().await?;
        for item in exec::flatten(pages) {
            if item.get("pull_request").is_some() {
                continue;
            }
            let ours = item
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&writer));
            // The footer this provider appended: the last line, not a quotation of a marker.
            let marked = item["body"]
                .as_str()
                .is_some_and(|b| b.trim_end().lines().next_back() == Some(marker.as_str()));
            if ours && marked {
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
        fence.check("creating the issue").await?;
        let made = self
            .write_json(
                "POST",
                &format!("repos/{full}/issues"),
                &json!({
                    "title": issue.title,
                    "body": format!("{}\n\n{marker}\n", issue.body.trim_end()),
                    "labels": issue.labels,
                }),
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
        fence: &Fence<'_>,
    ) -> Result<Rerun> {
        input_head(head)?;
        let checks = self.commit_checks(repo, head).await?;
        let Some(check) = checks.iter().find(|c| c.name == name) else {
            return Ok(Rerun::NotFound);
        };
        if check.is_commit_status() {
            return Ok(Rerun::NotRerunnable);
        }
        if check.status != "completed" {
            return Ok(Rerun::AlreadyRunning);
        }
        fence.check("asking for the check to run again").await?;
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!(
            "repos/{}/check-runs/{}/rerequest",
            self.full(repo),
            check.id
        ));
        exec::write(&scoped, "POST", &path, &[]).await?;
        Ok(Rerun::Requested)
    }
}
