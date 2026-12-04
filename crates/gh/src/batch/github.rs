use hgl_ai_proto::{TreeRecord, check_branch};

use crate::exec::Gh;
use crate::forge::{self, BranchPulls, Forge, ForgeWrite as _, NewPullRequest, PullIdentity};
use crate::{Error, Result, gate, invalid, precheck, redacted_gh_error, state, tier};

use super::{Batch, Drop, LandLock, Member, MemberHead, Service};

impl<G: Gh> Service<'_, G> {
    fn forge(&self) -> Result<crate::forge::Adapter<'_, G>> {
        crate::forge::for_repo(self.gh, self.settings, self.repo)
    }

    /// Where the batch's Git push goes: this repository's GitHub HTTPS URL at the default API
    /// (where Git authenticates through `gh`), or a local rehearsal path. Anything else is
    /// refused before publication.
    fn publication_target(&self) -> Result<()> {
        let resolved = self.settings.resolved_repo(self.repo);
        // The API writes are made as the repository's own credential when one is configured
        // (#831), but the Git push authenticates through the executor: two principals.
        if self
            .settings
            .role_credential_for(self.repo)
            .token_file
            .is_some()
        {
            return Err(invalid(
                "batch publication needs the Git push and the API writes made as one principal; this repository has its own write credential",
            ));
        }
        if !resolved.is_default_github_api() {
            return Err(invalid(
                "batch writes reach only the default GitHub API; this repository resolves elsewhere",
            ));
        }
        // The branch push goes through Git: only GitHub's HTTPS URL of this repository uses
        // the same `gh` credential as the API writes. A local path (a rehearsal or fixture
        // repository) has no forge principal. Any other destination, SSH included, is refused
        // before publication.
        let url = self.settings.clone_url_for(self.repo);
        let same_repo = resolved.git_push_uses_api_principal(&url);
        let local = url.starts_with('/') && !url.contains("..");
        if !same_repo && !local {
            return Err(invalid(
                "batch publication pushes only to this repository's GitHub HTTPS URL, where Git uses the API writer's credential",
            ));
        }
        Ok(())
    }

    /// The target is on a forge this caller can read from, the Git push reaches the verified
    /// repository as the same principal, and the identity the writes are made as (the
    /// repository's own credential, not the executor's) is a trusted note author.
    pub(super) async fn github_writer(&self) -> Result<()> {
        forge::require_default_profile(self.settings, self.repo, "batch")?;
        self.publication_target()?;
        let login = forge::for_repo(self.gh, self.settings, self.repo)?
            .writer_login()
            .await?;
        if !self.trusted_author(Some(&login)) {
            return Err(invalid(
                "batch writes require an authenticated GitHub note author",
            ));
        }
        Ok(())
    }

    fn trusted_author(&self, login: Option<&str>) -> bool {
        login.is_some_and(|login| {
            self.settings
                .note_authors
                .iter()
                .any(|author| login.eq_ignore_ascii_case(author))
        })
    }

    pub(super) async fn main(&self) -> Result<String> {
        self.forge()?
            .main_head(self.repo)
            .await
            .map_err(redacted_gh_error(
                "could not verify the current main commit",
            ))
    }

    async fn pull(&self, number: u64) -> Result<(gate::Pr, PullIdentity)> {
        let (pr, raw) = self.read_pull(number).await?;
        if !self.is_open_main(&pr, &raw, number) {
            return Err(invalid(format!(
                "#{number} must be open against main in the batch repository"
            )));
        }
        Ok((pr, raw))
    }

    async fn read_pull(&self, number: u64) -> Result<(gate::Pr, PullIdentity)> {
        let identity = self
            .forge()?
            .pull_identity(self.repo, number)
            .await
            .map_err(redacted_gh_error("could not read batch pull request"))?;
        Ok((identity.pr.clone(), identity))
    }

    fn is_open_main(&self, pr: &gate::Pr, raw: &PullIdentity, number: u64) -> bool {
        let full = self.settings.full(self.repo);
        pr.number == number
            && !pr.merged
            && pr.state == "open"
            && pr.base == "main"
            && pr.head_is_on(&full)
            && raw
                .base_repo
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(&full))
    }

    async fn member_pr(&self, at: &MemberHead) -> Result<gate::Pr> {
        let (pr, _) = self.pull(at.pr).await?;
        if pr.draft || pr.head != at.head {
            return Err(invalid(format!(
                "#{} changed head or became a draft",
                at.pr
            )));
        }
        if check_branch(&pr.branch).is_err()
            || precheck::sensitive(&pr.branch)
            || pr.branch.starts_with("codex/batch-")
        {
            return Err(invalid(format!("#{} has an invalid member branch", at.pr)));
        }
        Ok(pr)
    }

    pub(super) async fn current_member(&self, member: &Member) -> Result<gate::Pr> {
        let pr = self.member_pr(&member.at).await?;
        let trees = self.bus.trees().await?;
        if state::pr_task(&trees, self.repo, &pr.branch, member.pr) != member.task {
            return Err(invalid(format!("#{} changed its task binding", member.pr)));
        }
        Ok(pr)
    }

    pub(super) async fn admit_members(
        &self,
        main: &str,
        requested: &[MemberHead],
        trees: &[TreeRecord],
    ) -> Result<Vec<Member>> {
        let mut members = Vec::new();
        for at in requested {
            let pr = self.member_pr(at).await?;
            let task = state::pr_task(trees, self.repo, &pr.branch, at.pr);
            self.check_member(main, &pr, task, true).await?;
            members.push(Member {
                at: at.clone(),
                task,
            });
        }
        Ok(members)
    }

    pub(super) async fn verify_members(
        &self,
        main: &str,
        members: &[Member],
        clean: bool,
    ) -> Result<()> {
        if self.main().await? != main {
            return Err(invalid("main changed during the batch operation"));
        }
        let trees = self.bus.trees().await?;
        super::eligible_families(&trees, self.repo, members)?;
        for member in members {
            let pr = self.member_pr(&member.at).await?;
            if state::pr_task(&trees, self.repo, &pr.branch, member.pr) != member.task {
                return Err(invalid(format!("#{} changed its task binding", member.pr)));
            }
            self.check_member(main, &pr, member.task, clean).await?;
        }
        // Earlier PR reads may have preceded a push during later members' gate reads.
        for member in members {
            let pr = self.member_pr(&member.at).await?;
            if pr.review_tier != Some(2)
                || state::pr_task(&trees, self.repo, &pr.branch, member.pr) != member.task
            {
                return Err(invalid(format!(
                    "#{} changed tier or task during the batch operation",
                    member.pr
                )));
            }
        }
        if self.main().await? != main {
            return Err(invalid("main changed during the batch operation"));
        }
        Ok(())
    }

    async fn check_member(&self, main: &str, pr: &gate::Pr, task: u64, clean: bool) -> Result<()> {
        let landing_tier = tier::for_landing(
            self.gh,
            self.settings,
            self.repo,
            pr,
            main,
            None,
            Some(task),
        )
        .await
        .map_err(redacted_gh_error("could not verify batch member tier"))?;
        if landing_tier != tier::LandingTier::Labeled(2) {
            return Err(invalid(format!(
                "#{} is not tier 2 at the current head and main",
                pr.number
            )));
        }
        if clean {
            if gate::blocking_threads(self.gh, self.settings, self.repo, pr)
                .await
                .map_err(redacted_gh_error(
                    "could not read batch member review threads",
                ))?
                != 0
            {
                return Err(invalid(format!(
                    "#{} has unresolved review threads",
                    pr.number
                )));
            }
            if !self.green(&pr.head).await? {
                return Err(invalid(format!(
                    "#{} needs green CI at its head",
                    pr.number
                )));
            }
        }
        Ok(())
    }

    pub(super) async fn green(&self, head: &str) -> Result<bool> {
        let checks = self
            .forge()?
            .commit_checks(self.repo, head)
            .await
            .map_err(redacted_gh_error("could not verify batch check runs"))?;
        Ok(!checks.is_empty()
            && checks.iter().all(|c| !c.name.is_empty() && c.passed())
            && self
                .settings
                .gate_rules(self.repo)
                .required_checks
                .iter()
                .all(|name| checks.iter().any(|c| &c.name == name)))
    }

    pub(super) async fn verify_draft(&self, batch: &Batch, tips: &[&str]) -> Result<gate::Pr> {
        let pr = self.verify_batch_pull(batch, tips).await?;
        if !pr.draft {
            return Err(invalid(
                "batch pull request must be a draft to change the batch",
            ));
        }
        Ok(pr)
    }

    pub(super) async fn verify_batch_pull(&self, batch: &Batch, tips: &[&str]) -> Result<gate::Pr> {
        let (pr, raw) = self.pull(batch.draft()?).await?;
        if pr.branch != batch.branch(self.repo)
            || !tips.contains(&pr.head.as_str())
            || !self.trusted_author(raw.author.as_deref())
        {
            return Err(invalid("batch pull request identity or head changed"));
        }
        Ok(pr)
    }

    pub(super) async fn find_draft(&self, batch: &Batch) -> Result<Option<u64>> {
        let branch = batch.branch(self.repo);
        let listed = self
            .forge()?
            .branch_pulls(self.repo, &branch, BranchPulls::Any)
            .await
            .map_err(redacted_gh_error("invalid batch GitHub list"))?;
        // A pull request of unknown base could be the draft: never report absence past it.
        if listed.iter().any(|pr| pr.base.is_none()) {
            return Err(invalid("could not identify the existing batch draft"));
        }
        let existing: Vec<_> = listed
            .into_iter()
            .filter(|pr| pr.base.as_deref() == Some("main"))
            .collect();
        match existing.as_slice() {
            [] => Ok(None),
            [pr] => Some(pr.number)
                .filter(|n| *n != 0)
                .map(Some)
                .ok_or_else(|| invalid("could not identify the existing batch draft")),
            _ => Err(invalid(
                "more than one pull request matches the batch branch",
            )),
        }
    }

    pub(super) async fn create_draft(&self, batch: &Batch) -> Result<u64> {
        let request = NewPullRequest {
            title: batch.title(),
            body: format!(
                "Batch {} from `{}`. Review the integration diff and report one verdict per member.",
                batch.id, batch.main,
            ),
            branch: batch.branch(self.repo),
            base: "main".into(),
            draft: true,
        };
        let open = redacted_gh_error("could not open batch draft; retry the same command");
        forge::require_default_profile(self.settings, self.repo, "batch")?;
        forge::for_repo(self.gh, self.settings, self.repo)
            .map_err(redacted_gh_error(
                "could not open batch draft; retry the same command",
            ))?
            .open_pull_request(self.repo, &request)
            .await
            .map_err(|e| match e {
                Error::Response { .. } => invalid("could not identify the new batch draft"),
                e => open(e),
            })
            .map(|opened| opened.number)
    }

    pub(super) async fn rename_draft(&self, batch: &Batch) -> Result<()> {
        let retry = "could not update batch draft title; retry the same drop";
        forge::require_default_profile(self.settings, self.repo, "batch")?;
        forge::for_repo(self.gh, self.settings, self.repo)
            .map_err(redacted_gh_error(retry))?
            .retitle_pull_request(self.repo, batch.draft()?, &batch.title())
            .await
            .map_err(redacted_gh_error(retry))
    }

    pub(super) async fn sendback(&self, lock: &LandLock, batch: &Batch, drop: &Drop) -> Result<()> {
        let note = &drop.note;
        let id = note.msg_id();
        if self
            .bus
            .retained_note(Some(&note.recipient), 1, &id)
            .await?
            .is_some_and(|n| n.note == *note)
        {
            // The implementor may advance as soon as this note has been delivered.
            return Ok(());
        }
        let member = batch
            .members
            .iter()
            .find(|m| m.at == drop.member)
            .ok_or_else(|| invalid("pending sendback member is absent"))?;
        if !self.has_sendback(member.pr, &note.body).await? {
            let trees = self.bus.trees().await?;
            if !self
                .drop_receipt(batch, &trees)
                .await?
                .is_some_and(|(r, _)| r.seq == drop.receipt_seq)
            {
                return Err(invalid("the batch receipt changed before the sendback"));
            }
            self.verify_draft(batch, &[&batch.tip]).await?;
            self.verify_members(&batch.main, &batch.members, false)
                .await?;
            if !self.sendback_still_current(member, note).await? {
                return Err(invalid("batch sendback head, branch or recipient changed"));
            }
            self.guard(lock).await?;
            let retry = "could not post batch sendback; retry the same drop";
            forge::require_default_profile(self.settings, self.repo, "batch")?;
            forge::for_repo(self.gh, self.settings, self.repo)
                .map_err(redacted_gh_error(retry))?
                .post_comment(self.repo, member.pr, &note.body)
                .await
                .map_err(redacted_gh_error(retry))?;
            if !self.has_sendback(member.pr, &note.body).await? {
                return Err(invalid("batch sendback comment is not visible yet"));
            }
        }
        // The trusted comment commits the drop. An implementor who has already
        // advanced past it should not receive a second instruction at the old head.
        let retained: Vec<_> = batch
            .members
            .iter()
            .filter(|m| m.at != drop.member)
            .cloned()
            .collect();
        self.verify_draft(batch, &[&batch.tip]).await?;
        self.verify_members(&batch.main, &retained, false).await?;
        if !self.sendback_still_current(member, note).await? {
            return Ok(());
        }
        self.guard(lock).await?;
        self.bus.send(note).await?;
        Ok(())
    }

    async fn has_sendback(&self, pr: u64, body: &str) -> Result<bool> {
        let comments = self
            .forge()?
            .comment_records(self.repo, pr)
            .await
            .map_err(redacted_gh_error("invalid batch GitHub list"))?;
        Ok(comments.iter().any(|record| {
            self.trusted_author(Some(&record.comment.author)) && record.comment.body == body
        }))
    }

    async fn sendback_still_current(
        &self,
        member: &Member,
        note: &hgl_ai_proto::Note,
    ) -> Result<bool> {
        let (pr, raw) = self.read_pull(member.pr).await?;
        if !self.is_open_main(&pr, &raw, member.pr)
            || pr.draft
            || pr.head != member.head
            || note.branch.as_deref() != Some(pr.branch.as_str())
        {
            return Ok(false);
        }
        let trees = self.bus.trees().await?;
        let implementor = state::current_implementor(&trees, self.repo, member.task);
        Ok(
            state::pr_task(&trees, self.repo, &pr.branch, member.pr) == member.task
                && implementor.is_some_and(|tree| tree.seat == note.recipient),
        )
    }
}
