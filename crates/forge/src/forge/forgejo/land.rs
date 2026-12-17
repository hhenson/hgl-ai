//! The Forgejo provider's landing (slice 3c; FORGE-5, FORGE-15): "merge this PR at exactly
//! this head, or say why not".
//!
//! The lander makes the merge commit itself, with Git, from the forge's `main` and the pull
//! request's head as Git has them. Then, each write behind the landing lock, the hold and
//! the repository's reconcile fence:
//!
//! 1. the merge is staged on the second host as `refs/landing/<pr>` (create-only, or over an
//!    earlier attempt's ref);
//! 2. the pull request is confirmed open at the head asked for, then the forge's `main` is
//!    moved from exactly the base the gate saw to the merge (`--force-with-lease`), so a
//!    moved head or base refuses (PC-1) and of two landers on one tip one moves it (PC-11);
//! 3. the second host's `main` follows;
//! 4. the pull request is marked merged by that commit (`manually-merged`) and read back;
//! 5. the staged ref, its work done, is deleted.
//!
//! Each push to the second host is read back there (steps 1 and 3) and the landing goes on
//! only when the host shows it. A failure there names the second host and the step (no URL,
//! user or Git output), and alerts the controller once for the repository, pull request and
//! head (hgl-ai#1225); nothing is acknowledged.
//!
//! A head pushed in the window between the last check and the move cannot be fenced (the
//! forge takes no lease on a pull request's head): the reviewed head lands, the pull request
//! is not marked merged, and the answer says so and is not retried (PC-1's limit here).
//!
//! The acknowledgement (`landed.log`, `landed`) is the caller's, after this answers merged.
//! A restart reuses a staged merge whose parents are still the base and head (PC-10). One
//! stopped after `main` moved is finished by [`ForgejoForge::resume`], which the lander asks
//! before the gate while its record holds the intent. The findings answer is read from the
//! forge right before the merge ([`LandingChecks::check_findings`]), never from a mirror.

use chrono::Utc;
use hgl_ai_config::CommitIdentity;
use serde_json::{Value, json};

use super::{ForgejoForge, MAX_JSON, check_sha, pull_ref, resp};
use crate::forge::git::{GitEndpoint, GitWorkspace, PushStatus};
use crate::forge::http::Method;
use crate::forge::release_back::basic_git_auth;
use crate::forge::{
    Asked, Forge, IssueRef, LandingAttempt, LandingCheckpoint as Finished, LandingChecks,
    LandingTarget, Merge, PullRequest, ReviewState, Submission, closing,
};
use crate::guard::Guard;
use crate::{Error, Result, invalid};

#[cfg(all(test, feature = "integration-tests"))]
mod tests;

/// The refusal for a head or `main` that is not the one the gate passed (PC-1).
pub(super) const CHANGED: &str = "pull request or main changed after the gate";

/// The staged merge of pull request `number` on the second host (FORGE-15).
pub(crate) fn landing_ref(number: u64) -> String {
    format!("refs/landing/{number}")
}

/// The merge commit's author and committer.
fn lander_identity() -> CommitIdentity {
    CommitIdentity {
        name: "hgl-ai lander".into(),
        email: "lander@hgl-ai.invalid".into(),
    }
}

/// `HGL_STATE` key present while a restore's reconcile pass has not finished (FORGE-15).
fn reconcile_fence_key(repo: &str) -> String {
    format!("forge.reconcile.{}", hgl_ai_proto::repo_key(repo))
}

/// A failure after `main` moved: never a hold (which would let the caller drop the intent
/// the restart finishes from), always naming what is left.
fn unfinished(e: Error) -> Error {
    let what = match &e {
        Error::Held { .. } => "the hold began".to_owned(),
        // Only the successor can checkpoint the result or retire the stage.
        Error::LeaseLost(_) => return e,
        e => e.to_string(),
    };
    Error::LandingIncomplete(format!(
        "main moved to the staged merge, and finishing the landing stopped ({what}); landing it again finishes it"
    ))
}

fn acknowledged(pr: &PullRequest, merge: &str) -> bool {
    pr.base == "main"
        && pr.merged
        && pr
            .merge_commit
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(merge))
}

/// Interpret the last PR read before a mark and the read-back identically.
/// Only an open, unmerged PR at the original head on main can need a POST.
fn observed(target: &LandingTarget, merge: &str, live: PullRequest) -> Result<Option<Finished>> {
    // Both mains already hold the original merge. An unmerged replacement
    // may target another branch, but a reported merge must be ours on main.
    if live.merged && !acknowledged(&live, merge) {
        return Err(invalid("conflicting merge at acknowledgement"));
    }
    if live.head.eq_ignore_ascii_case(&target.head) {
        if live.base != "main" {
            return Err(invalid("pull request retargeted before acknowledgement"));
        }
        return Ok(if live.merged {
            Some(Finished::Marked(Box::new(live)))
        } else if live.state == "closed" {
            Some(Finished::Closed { retargeted: false })
        } else {
            None
        });
    }
    let left = if live.merged {
        "The forge marked the PR merged without the new head. Please reopen it."
    } else if live.state == "closed" {
        "The PR remains closed unmerged."
    } else {
        "The PR is left open."
    };
    Ok(Some(Finished::HeadMoved(format!(
        "main moved to {} on both hosts with the reviewed head {}. The PR was pushed to {} before acknowledgement. {left} The new head needs its own review and landing.",
        crate::short(merge),
        crate::short(&target.head),
        crate::short(&live.head),
    ))))
}

/// The Git side of one landing: an isolated workspace and the two remotes.
struct Remotes {
    ws: GitWorkspace,
    forge: GitEndpoint,
    mirror: GitEndpoint,
    /// The same identity moves main and acknowledges that move through the API.
    lander: String,
}

impl Remotes {
    /// None means the ref is absent. This permits a create-only repair, but
    /// cannot prove that a dispatch stopped at staging.
    async fn main_holds(&self, host: &GitEndpoint, staged: &str) -> Result<Option<bool>> {
        let Some(tip) = self
            .ws
            .fetch_ref_history(host, "refs/heads/main", "refs/hgl/main")
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            tip == staged || self.ws.is_ancestor(staged, &tip).await?,
        ))
    }
}

struct ConfirmedPull {
    held: bool,
    body: String,
    title: String,
    branch: String,
    head_repo: Option<String>,
}

fn opt_text(v: &Value, key: &str) -> Result<String> {
    match v.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) => Ok(String::new()),
        _ => Err(invalid(format!("unreadable pull request {key}"))),
    }
}

impl ForgejoForge<'_> {
    /// Stage landings on `mirror`, the second host's copy of the repository (FORGE-15).
    pub fn with_landing_mirror(mut self, mirror: &str) -> Self {
        self.landing_mirror = Some(mirror.to_owned());
        self
    }

    /// Tell the controller, through `route`, when the second host fails a landing.
    pub fn with_landing_alert(mut self, route: crate::forge::AlertRoute) -> Self {
        self.landing_alert = Some(route);
        self
    }

    /// The second host failed `step` of the landing of `target`: the controller is told once
    /// (a hub-less run, such as a dry run, has no one to tell), and the answer names the
    /// host and the step, never a URL, user or Git's output (PC-4). `moved`: whether the forge's
    /// `main` holds the landing (`None`: not known, a resumed landing whose staged ref could not
    /// be read).
    async fn second_host_failed(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        step: &str,
        moved: Option<bool>,
    ) -> Error {
        if let (Some(route), Some(bus)) = (&self.landing_alert, guard.bus()) {
            crate::forge::alert_second_host_once(
                route,
                bus,
                target.number,
                &target.head,
                step,
                moved,
            )
            .await;
        }
        invalid(format!("the second host {step}"))
    }

    /// `Ok(true)` when `full_ref` on the second host shows `merge` (or, for `main`, a commit
    /// past it); `Ok(false)` when it shows anything else; `Err` when it cannot be read.
    async fn mirror_holds(
        &self,
        r: &Remotes,
        full_ref: &str,
        merge: &str,
        past_ok: bool,
    ) -> Result<bool> {
        Ok(match r.ws.remote_ref(&r.mirror, full_ref).await? {
            Some(m) if m == merge => true,
            Some(m) => past_ok && r.ws.is_ancestor(merge, &m).await?,
            None => false,
        })
    }

    /// The lander's credential: it alone may move `main` (FORGE-4).
    fn landing_token(&self) -> Result<String> {
        let path = self
            .landing_token_file
            .as_deref()
            .ok_or_else(|| Error::Auth("no landing credential for this repository".into()))?;
        crate::forge::github::read_role_token(path)
    }

    async fn remotes(&self) -> Result<Remotes> {
        let mirror = self.landing_mirror.as_deref().ok_or_else(|| {
            invalid("no second host to stage the landing on (FORGE-15); configure [forge_install.backup]")
        })?;
        let token = self.landing_token()?;
        Ok(Remotes {
            ws: GitWorkspace::for_landing().await?,
            forge: GitEndpoint {
                url: self.resolved.clone_url.clone(),
                auth: basic_git_auth(&token),
            },
            mirror: GitEndpoint::unauthenticated(mirror),
            lander: token,
        })
    }

    /// Right before a landing write: the lease and the hold, the hub's reconcile fence, and
    /// the forge's repository not archived by a restore (FORGE-15: nothing lands before the
    /// pass ends).
    async fn admitted(&self, repo: &str, guard: Guard<'_>, step: &str) -> Result<()> {
        guard.check(step).await?;
        if let Some(bus) = guard.bus()
            && bus.state_get(&reconcile_fence_key(repo)).await?.is_some()
        {
            return Err(invalid(format!(
                "landing refused for {repo}: the reconcile pass has not finished"
            )));
        }
        let repository = self
            .get("repository", &self.repo_api(repo)?, MAX_JSON)
            .await?;
        if repository.get("archived").and_then(Value::as_bool) != Some(false) {
            return Err(invalid(format!(
                "landing refused for {repo}: the repository is archived awaiting reconcile"
            )));
        }
        Ok(())
    }

    /// The pull request open, not a draft, on `main`, at `target.head`, and the forge's
    /// `main` at `main` (PC-1), returning its live body, title and source branch.
    async fn confirm_target_with_pull(
        &self,
        target: &LandingTarget,
        main: &str,
    ) -> Result<ConfirmedPull> {
        let pr = self
            .pr_value(&target.repo, target.number, 512 * 1024)
            .await
            .map_err(|e| match e {
                Error::Response { .. } => invalid("unreadable landing target"),
                e => e,
            })?;
        let number = pr["number"].as_u64().unwrap_or(0);
        let open = pr["state"] == "open";
        let draft = pr["draft"] != false;
        let base = pr["base"]["ref"].as_str().unwrap_or_default();
        let head = pr["head"]["sha"].as_str().unwrap_or_default();
        if number != target.number
            || !open
            || draft
            || base != "main"
            || !head.eq_ignore_ascii_case(&target.head)
            || self.landing_main_head(&target.repo).await? != main
        {
            return Err(invalid(CHANGED));
        }
        // This runs again after staging, immediately before moving main.
        if !pr["labels"].is_array() {
            return Err(invalid("unreadable landing labels"));
        }
        let held = crate::forge::types::pull_held(&pr)?;
        let body = opt_text(&pr, "body")?;
        let title = match pr.get("title") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let branch = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
        let head_repo = pr
            .pointer("/head/repo/full_name")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase());
        Ok(ConfirmedPull {
            held,
            body,
            title,
            branch,
            head_repo,
        })
    }

    fn check_closing_keywords(
        &self,
        target: &LandingTarget,
        confirmed: &ConfirmedPull,
        commits: &[(String, String)],
        extra_declared: &[IssueRef],
    ) -> Option<String> {
        let full = self.full(&target.repo);
        let mut declared = extra_declared.to_vec();
        if let Some(task) = closing::branch_task_issue(
            &full,
            &confirmed.branch,
            self.branch_prefix.as_deref().unwrap_or(""),
            confirmed.head_repo.as_deref(),
        ) {
            declared.push(task);
        }
        declared.extend(closing::parse_closes_task_fields(&full, &confirmed.body));
        let findings = closing::closing_findings(
            &full,
            &confirmed.body,
            Some(&confirmed.title),
            commits,
            &declared,
        );
        if let Some(warnings) = &findings.warnings {
            // Named references Forgejo will not act on: reported, never a refusal (hgl-ai#1787).
            tracing::warn!("{full}: {warnings}");
        }
        findings.refusal
    }

    /// [`Forge::merge_at_head`]: the owner's word, the caller's checks, the target confirmed,
    /// the findings and closing keywords read now, then the merge staged and `main` moved.
    pub(super) async fn land_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        check_sha("landing", main)?;
        let done = |m: Merge| Ok((Submission::new(Asked::Done(m)), LandingAttempt::default()));
        let refused = |why: String| done(Merge::Refused { why, stop: None });
        guard.check("reading the landing target").await?;
        if self
            .latest_owner_review(target)
            .await?
            .is_some_and(|r| r.state == ReviewState::ChangesRequested)
        {
            return refused("owner has requested changes on this pull request".into());
        }
        if let Some(why) = checks.check_stack().await? {
            return refused(why);
        }
        guard.check_hold("confirming the landing target").await?;
        let confirmed = self.confirm_target_with_pull(target, main).await?;
        if confirmed.held {
            return refused(crate::forge::LANDING_HOLD.into());
        }
        guard.confirm_lock("merging the gated head").await?;
        if let Some(why) = checks.check_automatic().await? {
            return refused(why);
        }
        if let Some(why) = checks.check_findings().await? {
            return refused(why);
        }
        let declared = checks.declared_closing_issues().await?;
        if let Some(why) = self.check_closing_keywords(target, &confirmed, &[], &declared) {
            return refused(why);
        }
        let merged =
            Box::pin(self.stage_and_move(target, main, guard, confirmed, &declared, checks))
                .await?;
        done(merged)
    }

    async fn stage_and_move(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        initial: ConfirmedPull,
        declared: &[IssueRef],
        checks: &impl LandingChecks,
    ) -> Result<Merge> {
        let repo = target.repo.as_str();
        let head = target.head.to_ascii_lowercase();
        let r = self.remotes().await?;
        // The base and head as Git has them: the ones the gate passed, or nothing is made.
        let at_main =
            r.ws.fetch_ref_history(&r.forge, "refs/heads/main", "refs/hgl/main")
                .await?;
        let at_head =
            r.ws.fetch_ref_history(&r.forge, &pull_ref(target.number), "refs/hgl/head")
                .await?;
        if at_main.as_deref() != Some(main) || at_head.as_deref() != Some(head.as_str()) {
            return Err(invalid(CHANGED));
        }
        let commits = r.ws.commit_messages(main, &head).await?;
        if let Some(why) = self.check_closing_keywords(target, &initial, &commits, declared) {
            return Ok(Merge::Refused { why, stop: None });
        }
        drop(initial);
        let staged_ref = landing_ref(target.number);
        let staged = match r
            .ws
            .fetch_ref_history(&r.mirror, &staged_ref, "refs/hgl/staged")
            .await
        {
            Ok(staged) => staged,
            Err(_) => {
                let step = format!("could not be read for `{staged_ref}`; nothing moved");
                return Err(self
                    .second_host_failed(target, guard, &step, Some(false))
                    .await);
            }
        };
        // An earlier attempt's merge of this base and head is this landing's (PC-10).
        let reused = match &staged {
            Some(m) if r.ws.parents_of(m).await? == [main.to_owned(), head.clone()] => {
                Some(m.clone())
            }
            _ => None,
        };
        let merge = match reused {
            Some(m) => m,
            None => {
                let Some(tree) = r.ws.merge_tree(main, &head).await? else {
                    return Ok(Merge::Refused {
                        why: "the head conflicts with main".into(),
                        stop: None,
                    });
                };
                let message = format!(
                    "Merge pull request #{}\n\nHead: {head}\nBase: {main}\n",
                    target.number
                );
                r.ws.commit_tree(
                    &tree,
                    &[main, &head],
                    &message,
                    &lander_identity(),
                    Utc::now(),
                )
                .await?
            }
        };
        if let Some(expected) = checks.expected_tree()
            && r.ws.tree_of(&merge).await? != expected
        {
            return Ok(Merge::Refused {
                why: "owner-authorized tree changed".into(),
                stop: None,
            });
        }
        // 1. Staged off the host before `main` moves (FORGE-15).
        self.admitted(repo, guard, "staging the landing").await?;
        if staged.as_deref() != Some(merge.as_str()) {
            let pushed =
                r.ws.push_ref(
                    &r.mirror,
                    &merge,
                    &staged_ref,
                    Some(staged.as_deref().unwrap_or("")),
                )
                .await;
            // The ref read back from the host that took it, before `main` moves.
            if pushed.is_err()
                || !matches!(
                    self.mirror_holds(&r, &staged_ref, &merge, false).await,
                    Ok(true)
                )
            {
                let step = format!("did not take `{staged_ref}`; nothing moved");
                return Err(self
                    .second_host_failed(target, guard, &step, Some(false))
                    .await);
            }
        }
        checks.check_review().await?;
        // 2. The exact head, then `main` from exactly the base the gate saw (PC-1, PC-11).
        self.admitted(repo, guard, "moving main").await?;
        {
            let confirmed = self.confirm_target_with_pull(target, main).await?;
            if confirmed.held {
                return Ok(Merge::Refused {
                    why: crate::forge::LANDING_HOLD.into(),
                    stop: None,
                });
            }
            if let Some(why) = self.check_closing_keywords(target, &confirmed, &commits, declared) {
                return Ok(Merge::Refused { why, stop: None });
            }
        }
        Box::pin(checks.before_dispatch(Some(&merge))).await?;
        let push = match r
            .ws
            .push_ref_status(&r.forge, &merge, "refs/heads/main", Some(main))
            .await
        {
            Ok(PushStatus::Pushed) => Ok(()),
            Ok(PushStatus::Rejected) => {
                checks.push_stopped().await?;
                Err(invalid("git push failed"))
            }
            Err(e) => Err(e),
        };
        if let Err(e) = push {
            // The answer lost after the move is the move; another `main` refuses.
            match r.ws.remote_ref(&r.forge, "refs/heads/main").await? {
                Some(now) if now == merge => {}
                Some(now) if now == main => return Err(e),
                _ => return Err(invalid(CHANGED)),
            }
        }
        if let Some(journal) = self.landing_journal {
            journal
                .primary_confirmed(target, &merge)
                .await
                .map_err(unfinished)?;
        }
        match Box::pin(self.finish_moved(target, &merge, &r, guard, None))
            .await
            .map_err(unfinished)?
        {
            Finished::Marked(_) => Ok(Merge::Merged { uuid: None }),
            Finished::Closed { .. } => Err(Error::LandingIncomplete(
                "main moved but the pull request closed unmerged".into(),
            )),
            Finished::HeadMoved(reason) => Err(Error::LandingHeadMoved(reason)),
        }
    }

    /// Step 3. Once primary holds the merge, mirror it independently of
    /// whether the PR head can still be acknowledged (FORGE-15).
    async fn advance_mirror(
        &self,
        target: &LandingTarget,
        merge: &str,
        r: &Remotes,
        guard: Guard<'_>,
    ) -> Result<()> {
        guard.check("moving the second host's main").await?;
        const NOT_TAKEN: &str = "did not take `main`";
        let shown = match r.ws.remote_ref(&r.mirror, "refs/heads/main").await {
            Ok(shown) => shown,
            Err(_) => {
                let step = "could not be read for `main`";
                return Err(self
                    .second_host_failed(target, guard, step, Some(true))
                    .await);
            }
        };
        let old = match &shown {
            Some(m) if m == merge || r.ws.is_ancestor(merge, m).await? => None,
            Some(m) if r.ws.is_ancestor(m, merge).await? => Some(m.as_str()),
            Some(_) => {
                return Err(self
                    .second_host_failed(
                        target,
                        guard,
                        "has a `main` that is not behind the landing; reconcile it (FORGE-15)",
                        Some(true),
                    )
                    .await);
            }
            None => Some(""),
        };
        if let Some(old) = old {
            guard.check("pushing the second host's main").await?;
            // The ref read back from the host that took it, before the acknowledgement.
            let pushed =
                r.ws.push_ref(&r.mirror, merge, "refs/heads/main", Some(old))
                    .await;
            if pushed.is_err()
                || !matches!(
                    self.mirror_holds(r, "refs/heads/main", merge, true).await,
                    Ok(true)
                )
            {
                return Err(self
                    .second_host_failed(target, guard, NOT_TAKEN, Some(true))
                    .await);
            }
        }
        Ok(())
    }

    /// Steps 3 to 5, once the forge's `main` holds `merge`.
    async fn finish_moved(
        &self,
        target: &LandingTarget,
        merge: &str,
        r: &Remotes,
        guard: Guard<'_>,
        recovery: Option<&PullRequest>,
    ) -> Result<Finished> {
        if let Some(pr) = recovery {
            // A reported merge requires independent confirmation on both hosts.
            // A repair needs a stable head and a PR still targeting main.
            if r.main_holds(&r.mirror, merge).await? != Some(true) {
                let live = self.fetch_pr(&target.repo, target.number).await?;
                if pr.merged
                    || live.merged
                    || pr.base != "main"
                    || live.base != "main"
                    || !live.head.eq_ignore_ascii_case(&pr.head)
                {
                    return Err(invalid("second host main does not hold the staged merge"));
                }
                self.advance_mirror(target, merge, r, guard).await?;
            }
        } else {
            self.advance_mirror(target, merge, r, guard).await?;
        }
        // 4. The pull request shown merged by this commit, only while it is at the head that
        // landed: one pushed since is not marked (Forgejo would mark it whatever its head).
        guard
            .check("reading the pull request before acknowledgement")
            .await?;
        let live = self.fetch_pr(&target.repo, target.number).await?;
        guard.check_hold("finishing the acknowledgement").await?;
        if let Some(pr) = recovery
            && (!live.head.eq_ignore_ascii_case(&pr.head)
                || (pr.merged && !live.merged)
                || (pr.state == "closed" && live.state == "open"))
        {
            return Err(invalid("pull request changed during recovery"));
        }
        // Only a dispatched service ask can checkpoint a base-only change.
        // Both hosts already hold the merge: a retarget cannot authorize
        // mirror repair above, a mark below or a wrong-base acknowledgement.
        let finished = if let Some(pr) = recovery
            && pr.head.eq_ignore_ascii_case(&target.head)
            && pr.base != "main"
        {
            if pr.merged
                || live.merged
                || live.base != pr.base
                || pr.base.is_empty()
                || self
                    .landing_journal
                    .and_then(|j| j.recovery_stage())
                    .is_none()
            {
                return Err(invalid("landing target or acknowledgement changed"));
            }
            Finished::Closed { retargeted: true }
        } else {
            match observed(target, merge, live)? {
                Some(finished) => finished,
                None => self.mark_merged(target, merge, &r.lander, guard).await?,
            }
        };
        // On a fresh push leave an unexpected closure staged for reconciliation.
        // Never report it as a successful forge acknowledgement.
        if recovery.is_none() && matches!(finished, Finished::Closed { .. }) {
            return Ok(finished);
        }
        self.checkpoint_finished(target, merge, r, guard, &finished)
            .await?;
        Ok(finished)
    }

    async fn checkpoint_finished(
        &self,
        target: &LandingTarget,
        merge: &str,
        r: &Remotes,
        guard: Guard<'_>,
        finished: &Finished,
    ) -> Result<()> {
        // A restart can see a closed PR even though the new head never landed.
        // Keep the staged evidence if journaling fails and still let the caller
        // checkpoint the notice directly while it still owns the lease.
        guard
            .confirm_lock("checkpointing the acknowledgement")
            .await?;
        if let Some(journal) = self.landing_journal {
            if let Err(e) = journal.record(target, merge, finished).await {
                if !matches!(finished, Finished::HeadMoved(_)) || matches!(e, Error::LeaseLost(_)) {
                    return Err(e);
                }
                guard
                    .confirm_lock("saving the head change without a journal")
                    .await?;
                tracing::warn!(
                    repo = target.repo,
                    number = target.number,
                    "could not journal the post-push head change"
                );
                return Ok(());
            }
            guard.confirm_lock("retiring the landing stage").await?;
        }
        // 5. Both `main`s hold the merge: its staged ref is done with. A ref left behind is
        // harmless (it is in `main`), and is not an error of the landing.
        if let Err(e) =
            r.ws.delete_ref(&r.mirror, &landing_ref(target.number), merge)
                .await
        {
            tracing::warn!(
                "{} #{}: the staged landing ref was not deleted ({e})",
                target.repo,
                target.number
            );
        }
        Ok(())
    }

    /// Mark the pull request merged by `merge`, which `main` holds, and read it back.
    async fn mark_merged(
        &self,
        target: &LandingTarget,
        merge: &str,
        lander: &str,
        guard: Guard<'_>,
    ) -> Result<Finished> {
        let api = self.repo_api(&target.repo)?;
        let path = format!("{api}/pulls/{}/merge", target.number);
        let body = json!({
            "Do": "manually-merged",
            "MergeCommitID": merge,
            "head_commit_id": target.head,
        });
        guard
            .confirm_lock("marking the pull request merged")
            .await?;
        let sent = self.send_as(lander, Method::Post, &path, Some(&body)).await;
        // Whatever the request answered, the pull request read now says (PC-10).
        let pr = self.fetch_pr(&target.repo, target.number).await?;
        if let Some(finished) = observed(target, merge, pr)? {
            return Ok(finished);
        }
        match sent? {
            reply if (200..300).contains(&reply.status) => Err(resp(
                "merge",
                "the forge did not show the pull request merged by the landing",
            )),
            reply => Err(super::write::refused("merge", reply.status)),
        }
    }

    /// [`Forge::resume_landing`]: an earlier attempt staged this head's merge and moved
    /// `main` to it (or past it), and stopped before the pull request showed it merged.
    /// With a dispatched service stage, false without a closure checkpoint
    /// means both mains exclude the commit. An inconclusive read must error.
    pub(super) async fn resume(&self, target: &LandingTarget, guard: Guard<'_>) -> Result<bool> {
        let recovery = self.landing_journal.and_then(|j| j.recovery_stage());
        if self.landing_mirror.is_none() {
            if recovery.is_some() {
                return Err(Error::LandingIncomplete("missing landing mirror".into()));
            }
            return Ok(false);
        }
        let head = target.head.to_ascii_lowercase();
        guard.check("reading an earlier landing").await?;
        let pr = self.fetch_pr(&target.repo, target.number).await?;
        let changed = !pr.head.eq_ignore_ascii_case(&head);
        if recovery.is_none() && (changed || pr.state != "open") {
            return Ok(false);
        }
        let r = self.remotes().await?;
        let staged_ref = landing_ref(target.number);
        let fetched =
            r.ws.fetch_ref_history(&r.mirror, &staged_ref, "refs/hgl/staged")
                .await;
        let staged = match (fetched, recovery) {
            // The temporary ref is a source of Git objects, never authority
            // to replace the merge recorded before the primary push.
            (Ok(_), Some((_, merge))) => merge.to_owned(),
            (Ok(Some(staged)), None) => staged,
            (Ok(None), None) => return Ok(false),
            // Not known whether `main` moved: the staged merge is what it is compared with.
            (Err(_), _) => {
                let step =
                    format!("could not be read for `{staged_ref}`; the landing is not finished");
                return Err(self.second_host_failed(target, guard, &step, None).await);
            }
        };
        // Fetch primary history first so a missing stage can be recovered
        // from main, even when main has advanced beyond this merge.
        guard.check("reading an earlier landing").await?;
        let primary = r
            .main_holds(&r.forge, &staged)
            .await
            .map_err(|_| Error::LandingIncomplete("cannot verify the primary main".into()))?
            .ok_or_else(|| Error::LandingIncomplete("cannot verify a missing main ref".into()))?;
        if !primary {
            if let Some((base, _)) = recovery
                && !self
                    .landing_journal
                    .is_some_and(|j| j.submission_excluded())
            {
                // The exact-base push may have succeeded before either
                // confirmation was saved. Seeing that base again proves
                // nothing. Only a different advance from it, excluding
                // our merge, can rule out the conditional push.
                let tip = r.ws.resolve_commit("refs/hgl/main").await?;
                if tip == base || !r.ws.is_ancestor(base, &tip).await? {
                    return Err(Error::LandingIncomplete(
                        "primary push outcome is still unknown".into(),
                    ));
                }
            }
            // A vanished stage need not be present in a fresh workspace.
            // Exclusion needs both full histories, but no parent objects
            // for a commit that is on neither host.
            if recovery.is_some()
                && (pr.merged || r.main_holds(&r.mirror, &staged).await? != Some(false))
            {
                return Err(Error::LandingIncomplete(
                    "cannot verify the staged merge on the forge's main".into(),
                ));
            }
            return Ok(false);
        }
        let parents =
            r.ws.parents_of(&staged)
                .await
                .map_err(|_| Error::LandingIncomplete("cannot verify the staged parents".into()))?;
        if parents.len() != 2
            || parents[1] != head
            || recovery.is_some_and(|(base, _)| parents[0] != base)
        {
            if recovery.is_some() {
                return Err(Error::LandingIncomplete(
                    "dispatch parents do not match".into(),
                ));
            }
            return Ok(false);
        }
        if recovery.is_some()
            && let Some(journal) = self.landing_journal
        {
            journal
                .primary_confirmed(target, &staged)
                .await
                .map_err(unfinished)?;
        }
        self.admitted(&target.repo, guard, "finishing an earlier landing")
            .await?;
        if pr.merged && !acknowledged(&pr, &staged) {
            return Err(unfinished(invalid(
                "landing target or acknowledgement changed",
            )));
        }
        if recovery.is_none()
            && let Some(journal) = self.landing_journal
        {
            guard.confirm_lock("taking over the direct landing").await?;
            journal
                .adopt(target, &parents[0], &staged)
                .await
                .map_err(unfinished)?;
        }
        let finished = Box::pin(self.finish_moved(target, &staged, &r, guard, Some(&pr)))
            .await
            .map_err(unfinished)?;
        match finished {
            Finished::Marked(_) => Ok(true),
            // The service journal owns the closed result, not a later PR read.
            Finished::Closed { .. } => Ok(false),
            Finished::HeadMoved(reason) => Err(Error::LandingHeadMoved(reason)),
        }
    }

    /// [`Forge::update_branch`]: Forgejo merges `main` into the pull request's branch, asked
    /// only while the head is the one expected.
    pub(super) async fn update_at_head(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
    ) -> Result<()> {
        check_sha("branch update", expected_head)?;
        if !self
            .head_now(repo, number)
            .await?
            .eq_ignore_ascii_case(expected_head)
        {
            return Err(invalid("pull request head moved before its update"));
        }
        let api = self.repo_api(repo)?;
        let reply = self
            .send(
                Method::Post,
                &format!("{api}/pulls/{number}/update?style=merge"),
                None,
            )
            .await
            .map_err(|e| match e {
                Error::Unsupported(_) => Error::Unsupported("update_branch".into()),
                e => e,
            })?;
        match reply.status {
            200 => Ok(()),
            status => Err(super::write::refused("branch update", status)),
        }
    }
}
