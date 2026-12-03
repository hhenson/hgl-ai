//! The GitHub provider's writes (FORGE-2): REST paths, request bodies, and the reads a write
//! needs to answer. The once-only record around each (lease, intent, read-back) is the
//! caller's; the provider only makes the result true or says why not.

use serde_json::{Value, json};

use super::{GithubForge, resp};
use crate::exec::{self, Gh};
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, ForgeWrite, GitlinkCommit, NewPullRequest,
    PostedComment, PublishedBranch, ThreadResolution, ThreadResolveOutcome,
};
use crate::{Error, Result, invalid, short};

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

/// The commit a ref names, if the branch exists.
fn tip_of(value: &Value) -> Option<String> {
    value
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .map(String::from)
        .filter(|t| hgl_ai_proto::check_head(t).is_ok())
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
    /// made.
    async fn point_branch(&self, full: &str, branch: &str, sha: &str) -> Result<()> {
        match self
            .get(&format!("repos/{full}/git/ref/heads/{branch}"))
            .await
        {
            Ok(_) => {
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
}

impl<G: Gh> ForgeWrite for GithubForge<'_, G> {
    /// The GitHub provider's resolution write is #831's (GraphQL `resolveReviewThread` and a
    /// reply); until it lands here the entry cannot be satisfied.
    async fn resolve_thread(
        &self,
        _repo: &str,
        _resolution: &ThreadResolution,
    ) -> Result<ThreadResolveOutcome> {
        Err(Error::Unsupported("resolve_thread".into()))
    }

    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
    ) -> Result<BranchMergeOutcome> {
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!("repos/{}/merges", self.full(repo)));
        let body = json!({
            "base": merge.branch,
            "head": merge.commit,
            "commit_message": merge.message,
        });
        let (out, shown) = exec::send_json(&scoped, "POST", &path, &body).await?;
        // 204 (already contained) and 404, 409, 422 (a conflict, or a branch or commit that
        // is gone) are the forge's refusal; nothing was written.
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
        let json: Value = serde_json::from_str(&out.stdout)
            .map_err(|_| Error::Invalid("train merge response invalid".into()))?;
        let sha = json
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Invalid("train merge did not return a commit".into()))?;
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        Ok(BranchMergeOutcome::Merged {
            commit: sha.to_string(),
        })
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

    async fn open_pull_request(&self, repo: &str, request: &NewPullRequest) -> Result<u64> {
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
        made.get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(|| resp("pull request", "no pull request number"))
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
    ) -> Result<PublishedBranch> {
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
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
            .ok_or_else(|| invalid("invalid pin tree sha"))?;
        // A branch an earlier attempt made (its pull request not opened): reused when its
        // tip is the commit this would make (r5's F7 at b8b0ef2b on #257).
        if let Some(tip) = self.made_before(&full, &commit.branch, main, tree).await? {
            return Ok(PublishedBranch {
                head: tip,
                reused: true,
            });
        }
        let made = self
            .write_json(
                "POST",
                &format!("repos/{full}/git/commits"),
                &json!({"message": commit.message, "tree": tree, "parents": [main]}),
            )
            .await?;
        let sha = made
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("no commit sha"))?
            .to_string();
        self.point_branch(&full, &commit.branch, &sha).await?;
        Ok(PublishedBranch {
            head: sha,
            reused: false,
        })
    }
}
