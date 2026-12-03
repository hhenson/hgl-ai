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
    Rerun, ReviewState, ReviewSubmission, ReviewVerdict, ThreadReply, ThreadResolution,
};

use crate::{Error, Result, invalid, short};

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

    /// The merge of [`ForgeWrite::merge_into_branch`] on the temporary branch `temp`, and the
    /// conditional fast-forward of the destination to its result.
    async fn merge_on(
        &self,
        full: &str,
        merge: &BranchMerge,
        temp: &str,
        fence: &Fence<'_>,
    ) -> Result<BranchMergeOutcome> {
        let refs = format!("repos/{full}/git/refs");
        let start = json!({"ref": format!("refs/heads/{temp}"), "sha": merge.expected_head});
        let make = || self.write_json("POST", &refs, &start);
        fence.check("making the temporary branch").await?;
        match make().await {
            Ok(_) => {}
            Err(e) if crate::guard::stopped(&e) => return Err(e),
            Err(e) if exec::http_status(&e.to_string()) == Some(422) => {
                // Left by an attempt that stopped: replaced, so it starts at the expected head.
                fence.check("replacing the temporary branch").await?;
                let scoped = self.scoped_gh();
                let path = self.endpoint(&format!("repos/{full}/git/refs/heads/{temp}"));
                exec::write(&scoped, "DELETE", &path, &[]).await?;
                fence.check("making the temporary branch").await?;
                make().await?;
            }
            Err(e) => return Err(e),
        }
        fence.check("merging on the temporary branch").await?;
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!("repos/{full}/merges"));
        let body = json!({
            "base": temp,
            "head": merge.commit,
            "commit_message": merge.message,
        });
        let (out, shown) = exec::send_json(&scoped, "POST", &path, &body).await?;
        // 204 (already contained) and 404, 409, 422 (a conflict, or a commit that is gone)
        // are the forge's refusal; nothing was changed on the destination.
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
        fence.check("moving the branch to the merge").await?;
        match self
            .write_json(
                "PATCH",
                &format!("repos/{full}/git/refs/heads/{}", merge.branch),
                &json!({"sha": sha, "force": false}),
            )
            .await
        {
            Ok(_) => Ok(BranchMergeOutcome::Merged { commit: sha }),
            Err(e) if crate::guard::stopped(&e) => Err(e),
            // Not a fast-forward: the branch holds something the merge does not contain.
            Err(e) if exec::http_status(&e.to_string()) == Some(422) => {
                Ok(BranchMergeOutcome::Moved)
            }
            Err(e) => Err(e),
        }
    }
}

impl<G: Gh> ForgeWrite for GithubForge<'_, G> {
    /// GitHub's merge has no expected-head parameter, so the update of the destination is
    /// made conditional another way: the merge is made on a temporary branch that starts at the
    /// expected head, and the destination is then fast-forwarded to the result. The
    /// fast-forward is refused when the destination holds anything the merge does not
    /// contain, so a push in between leaves the destination as it was ([`Moved`]), never
    /// merged on another head.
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
        let tip = match self
            .get(&format!("repos/{full}/git/ref/heads/{}", merge.branch))
            .await
        {
            Ok(v) => tip_of(&v).ok_or_else(|| resp("branch", "malformed branch head"))?,
            Err(e) if exec::is_not_found(&e) => return Ok(BranchMergeOutcome::Refused),
            Err(e) => return Err(e),
        };
        if tip != merge.expected_head {
            return Ok(BranchMergeOutcome::Moved);
        }
        let temp = format!(
            "hgl-merge/{}-{}",
            short12(&merge.expected_head),
            short12(&merge.commit)
        );
        let result = self.merge_on(&full, merge, &temp, fence).await;
        // The temporary branch is ours alone and is not needed once the destination moved or
        // the merge was refused. A failed cleanup is not the merge's failure: the next attempt
        // removes a leftover before making its own.
        if fence.check("removing the temporary branch").await.is_ok() {
            let scoped = self.scoped_gh();
            let path = self.endpoint(&format!("repos/{full}/git/refs/heads/{temp}"));
            if let Err(e) = exec::write(&scoped, "DELETE", &path, &[]).await {
                tracing::warn!("{repo}: could not remove the temporary merge branch: {e}");
            }
        }
        result
    }

    async fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        let path = format!("repos/{}/issues/{number}/comments", self.full(repo));
        match self.write_json("POST", &path, &json!({"body": body})).await {
            Ok(posted) => Ok(CommentOutcome::Posted(PostedComment {
                created_at: posted["created_at"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            })),
            Err(Error::Command { msg, .. })
                if msg.contains("HTTP 403") || msg.contains("HTTP 404") =>
            {
                tracing::warn!("{repo}#{number}: the forge declined the comment ({msg})");
                Ok(CommentOutcome::Declined)
            }
            Err(e) => Err(e),
        }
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

    /// GitHub has no mutation of a review thread that is conditional on the pull request's
    /// head: a push between any check and the mutation would resolve a finding of a head the
    /// caller never judged. FORGE-2: a provider that cannot meet an entry returns the typed
    /// error before writing, and the caller fails closed.
    async fn resolve_review_thread(
        &self,
        _repo: &str,
        _number: u64,
        expected_head: &str,
        _thread: &str,
        _fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        input_head(expected_head)?;
        Err(Error::Unsupported(
            "resolve_review_thread (GitHub cannot hold the head at the mutation)".into(),
        ))
    }

    /// As [`Self::resolve_review_thread`]: no reply on GitHub is conditional on the head.
    async fn reply_to_review_thread(
        &self,
        _repo: &str,
        _number: u64,
        expected_head: &str,
        _thread: &str,
        _body: &str,
        _fence: &Fence<'_>,
    ) -> Result<ThreadReply> {
        input_head(expected_head)?;
        Err(Error::Unsupported(
            "reply_to_review_thread (GitHub cannot hold the head at the reply)".into(),
        ))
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
        // What was recorded is what was asked for: an approval is not a request for changes.
        let recorded = match verdict {
            ReviewVerdict::Approve => review.state == ReviewState::Approved,
            ReviewVerdict::RequestChanges => review.state == ReviewState::ChangesRequested,
            ReviewVerdict::Comment => review.state == ReviewState::Other,
        };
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
        let writer = self.get("user").await?["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .ok_or_else(|| resp("user", "no login"))?
            .to_owned();
        for item in exec::flatten(pages) {
            if item.get("pull_request").is_some() {
                continue;
            }
            let ours = item
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&writer));
            let marked = item["body"]
                .as_str()
                .is_some_and(|b| b.lines().any(|line| line.trim_end() == marker));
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
