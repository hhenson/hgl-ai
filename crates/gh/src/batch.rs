//! Review batches. The repository's landing lock serializes changes, and a
//! fenced state record journals each intent before it reaches GitHub.

mod clean;
mod git;
mod github;
mod receipts;

use std::collections::BTreeSet;
use std::time::Duration;

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, Kind, Note, TreeRecord, Verdict};
use serde::{Deserialize, Serialize};

use crate::exec::Gh;
use crate::lock::{LandLock, holder};
use crate::{Error, Result, Settings, intent, invalid, state, tier, train};
use git::Git;

pub use receipts::{Review, review};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberHead {
    pub pr: u64,
    pub head: String,
}

impl std::str::FromStr for MemberHead {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        let (pr, head) = input.split_once('@').ok_or_else(bad_member)?;
        let member = Self {
            pr: pr.parse().map_err(|_| bad_member())?,
            head: head.into(),
        };
        member.validate()?;
        Ok(member)
    }
}

impl MemberHead {
    fn validate(&self) -> Result<()> {
        if self.pr == 0 || hgl_ai_proto::check_head(&self.head).is_err() {
            return Err(bad_member());
        }
        Ok(())
    }
}

fn bad_member() -> Error {
    invalid("give a positive PR number and a full commit ID as PR@HEAD")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    #[serde(flatten)]
    pub at: MemberHead,
    pub task: u64,
}

impl std::ops::Deref for Member {
    type Target = MemberHead;

    fn deref(&self) -> &MemberHead {
        &self.at
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub id: u64,
    pub main: String,
    pub tip: String,
    pub members: Vec<Member>,
    pub omitted: Vec<u64>,
    pub draft_pr: Option<u64>,
    pub dropped: Vec<MemberHead>,
    pub reviewer_families: Vec<Family>,
    requested: Vec<MemberHead>,
    #[serde(default, alias = "carry")]
    drop_source: Option<DropSource>,
    pending: Option<Drop>,
    /// The members that are small at their heads (PR, changed lines), as `open` counted
    /// them; not recorded.
    #[serde(skip)]
    pub small: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DropSource {
    // The original reviewed tip and member set also authorize later removals.
    tip: String,
    members: Vec<Member>,
    receipt_seq: u64,
    #[serde(default)]
    paths_proven: bool,
    // Overlap with another dropped member is harmless once both are gone.
    #[serde(default)]
    overlaps: BTreeSet<u64>,
    #[serde(default)]
    remaining_clean: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Drop {
    tip: String,
    member: MemberHead,
    #[serde(default, alias = "carry")]
    source: Option<DropSource>,
    receipt_seq: u64,
    note: Note,
    // A published note or a trusted comment whose member has since advanced.
    sent: bool,
}

impl Batch {
    pub fn branch(&self, repo: &str) -> String {
        format!("codex/batch-{repo}-{}", self.id)
    }

    pub fn title(&self) -> String {
        let prs: Vec<_> = self.members.iter().map(|m| format!("#{}", m.pr)).collect();
        format!("Batch {}: {}", self.id, prs.join(" "))
    }

    /// A disjoint-file proof is recorded. The receipt gate still requires green CI.
    pub fn carry_candidate(&self) -> bool {
        self.drop_source.as_ref().is_some_and(|source| {
            source.paths_proven
                && source.remaining_clean
                && self
                    .members
                    .iter()
                    .all(|m| !source.overlaps.contains(&m.pr))
        })
    }

    /// One line for each small member: it never has to wait for a batch, and its place here
    /// is the controller's exception (docs/roles.md).
    pub fn small_notes(&self) -> Vec<String> {
        self.small
            .iter()
            .map(|(pr, lines)| {
                format!("#{pr} is small ({lines} lines): it does not have to wait for this batch")
            })
            .collect()
    }

    fn draft(&self) -> Result<u64> {
        self.draft_pr
            .ok_or_else(|| invalid("batch draft is still being opened"))
    }

    fn after_drop(&self, drop: &Drop) -> Self {
        let mut next = self.clone();
        next.tip = drop.tip.clone();
        next.members.retain(|m| m.at != drop.member);
        next.dropped.push(drop.member.clone());
        next.drop_source.clone_from(&drop.source);
        next.pending = None;
        next
    }
}

struct Service<'a, G> {
    gh: &'a G,
    settings: &'a Settings,
    bus: &'a Bus,
    repo: &'a str,
}

impl<G: Gh> Service<'_, G> {
    async fn available(&self) -> Result<()> {
        if let Some(until) = intent::hold_now(self.bus).await? {
            return Err(Error::Held {
                until,
                before: "batch operation".into(),
            });
        }
        Ok(())
    }

    async fn lock(&self) -> Result<LandLock> {
        LandLock::acquire(
            self.bus,
            self.repo,
            &holder(self.settings, "review batch"),
            Duration::ZERO,
        )
        .await
    }

    async fn guard(&self, lock: &LandLock) -> Result<()> {
        self.available().await?;
        lock.confirm("batch write").await
    }

    async fn save(&self, lock: &LandLock, b: &Batch) -> Result<()> {
        self.guard(lock).await?;
        let json = serde_json::to_string(b).map_err(|_| invalid("could not encode batch state"))?;
        lock.record_write(self.bus, &key(self.repo, b.id), Some(&json))
            .await
    }

    async fn check_clean(
        &self,
        git: &Git,
        batch: &Batch,
        reason: Option<&str>,
        lock: Option<&LandLock>,
    ) -> Result<()> {
        if self.settings.batch_landing(self.repo) {
            return Ok(());
        }
        let reviews = crate::gate::clean::Reviews::read(self.bus, self.settings, self.repo).await?;
        let mut clean = Vec::new();
        for member in &batch.members {
            if reviews.has_candidate(member.pr, &member.head)
                && reviews
                    .clean(
                        &crate::forge::for_repo(self.gh, self.settings, self.repo)?,
                        git.path(),
                        &batch.main,
                        &self.current_member(member).await?,
                    )
                    .await?
            {
                clean.push(&member.at);
            }
        }
        if let Some(line) = clean::exception(self.repo, batch.id, &clean, reason)?
            && let Some(lock) = lock
        {
            self.guard(lock).await?;
            self.bus.decision_once(&line).await?;
        }
        Ok(())
    }

    /// The landing lock does not fence receipt writers. Read evidence again
    /// after the member checks, immediately before each publication.
    async fn before_publication(
        &self,
        git: &Git,
        batch: &Batch,
        reason: Option<&str>,
        lock: &LandLock,
    ) -> Result<()> {
        self.verify_members(&batch.main, &batch.members, true)
            .await?;
        self.check_clean(git, batch, reason, Some(lock)).await?;
        self.guard(lock).await
    }

    async fn open(
        &self,
        requested: Vec<MemberHead>,
        with_clean: Option<&str>,
        lock: Option<&LandLock>,
    ) -> Result<Batch> {
        self.available().await?;
        if lock.is_some() {
            self.writer_preflight().await?;
        }
        let main = self.main().await?;
        let prefix = prefix(self.repo);
        let mut last = 0;
        let mut existing = None;
        for key in self.bus.state_keys(&prefix).await? {
            let id = key
                .strip_prefix(&prefix)
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|n| *n != 0)
                .ok_or_else(|| invalid("invalid batch state key"))?;
            last = last.max(id);
            let old = read(self.bus, self.repo, id).await?;
            if old.main == main && old.requested == requested {
                existing = Some(old);
                break;
            }
        }
        if let Some(b) = &existing
            && b.draft_pr.is_some()
        {
            if b.pending.is_some() {
                return Err(invalid("a batch drop is pending; rerun it"));
            }
            self.verify_draft(b, &[&b.tip]).await?;
            self.verify_members(&main, &b.members, false).await?;
            // `small` is not recorded: count the recorded heads again, so a repeated open
            // reports the same small members as the first.
            let url = self.settings.clone_url_for(self.repo);
            let git = Git::fetch(&url, &main, &b.members, self.gh.git_read_token()).await?;
            self.check_clean(&git, b, with_clean, lock).await?;
            let mut batch = b.clone();
            batch.small = small_members(
                &git,
                &main,
                &batch.members,
                self.settings.small_lines(self.repo),
            )
            .await?;
            return Ok(batch);
        }
        let trees = self.bus.trees().await?;
        let input = if let Some(b) = &existing {
            b.members.clone()
        } else {
            self.admit_members(&main, &requested, &trees).await?
        };
        let id = match &existing {
            Some(b) => b.id,
            None => last
                .checked_add(1)
                .ok_or_else(|| invalid("batch counter exhausted"))?,
        };
        let url = self.settings.clone_url_for(self.repo);
        let git = Git::fetch(&url, &main, &input, self.gh.git_read_token()).await?;
        if lock.is_some() {
            git.check_push_destination(&url).await?;
        }
        let (tip, members) = git.integrate(id, &main, &input).await?;
        if members.len() < 3 {
            return Err(invalid("fewer than three members merged into the batch"));
        }
        let mut batch = if let Some(b) = existing {
            if b.tip != tip || b.members != members {
                return Err(invalid("could not reproduce the recorded batch tip"));
            }
            b
        } else {
            let reviewer_families = eligible_families(&trees, self.repo, &members)?;
            let omitted = requested
                .iter()
                .filter(|r| !members.iter().any(|m| m.at == **r))
                .map(|r| r.pr)
                .collect();
            Batch {
                id,
                main,
                tip,
                members,
                omitted,
                reviewer_families,
                requested,
                draft_pr: None,
                dropped: Vec::new(),
                pending: None,
                drop_source: None,
                small: Vec::new(),
            }
        };
        batch.small = small_members(
            &git,
            &batch.main,
            &batch.members,
            self.settings.small_lines(self.repo),
        )
        .await?;
        let Some(lock) = lock else {
            self.verify_members(&batch.main, &batch.members, true)
                .await?;
            self.check_clean(&git, &batch, with_clean, None).await?;
            return Ok(batch);
        };
        self.check_clean(&git, &batch, with_clean, Some(lock))
            .await?;
        let token = self.push_credential()?;
        self.save(lock, &batch).await?;
        let branch = batch.branch(self.repo);
        let remote = train::history::branch_head(&url, &branch, self.gh.git_read_token()).await?;
        match remote.as_deref() {
            Some(at) if at == batch.tip => (),
            Some(_) => return Err(invalid("batch branch is at an unexpected commit")),
            None => {
                self.before_publication(&git, &batch, with_clean, lock)
                    .await?;
                git.push(&url, &branch, "", &batch.tip, token.as_deref())
                    .await?;
            }
        }
        let number = match self.find_draft(&batch).await? {
            Some(number) => number,
            None => {
                self.before_publication(&git, &batch, with_clean, lock)
                    .await?;
                self.create_draft(&batch).await?
            }
        };
        batch.draft_pr = Some(number);
        self.verify_draft(&batch, &[&batch.tip]).await?;
        self.verify_members(&batch.main, &batch.members, false)
            .await?;
        // A receipt can race the draft POST. Reconcile after publication, including
        // on recovery, before recording the draft as open. On refusal the saved
        // batch still has no draft number and a retry can adopt the same draft.
        self.check_clean(&git, &batch, with_clean, Some(lock))
            .await?;
        self.save(lock, &batch).await?;
        Ok(batch)
    }

    async fn drop(&self, id: u64, member: &MemberHead, lock: Option<&LandLock>) -> Result<Batch> {
        self.available().await?;
        if lock.is_some() {
            self.writer_preflight().await?;
        }
        let mut batch = read(self.bus, self.repo, id).await?;
        let draft = batch.draft()?;
        if batch.dropped.contains(member) {
            return Ok(batch);
        }
        let removed = batch
            .members
            .iter()
            .find(|m| m.at == *member)
            .ok_or_else(|| invalid("member is absent at that head"))?;
        if batch.members.len() == 1 {
            return Err(invalid("a batch draft needs at least one remaining member"));
        }
        let retained: Vec<_> = batch
            .members
            .iter()
            .filter(|m| m.at != *member)
            .cloned()
            .collect();
        let url = self.settings.clone_url_for(self.repo);
        if batch
            .pending
            .as_ref()
            .is_some_and(|drop| &drop.member != member)
        {
            return Err(invalid("a different batch drop is pending"));
        }
        let inputs = if batch.pending.is_some() {
            &retained
        } else {
            &batch.members
        };
        let git = Git::fetch(&url, &batch.main, inputs, self.gh.git_read_token()).await?;
        if lock.is_some() {
            git.check_push_destination(&url).await?;
        }
        let (tip, integrated) = git.integrate(id, &batch.main, &retained).await?;
        if integrated != retained {
            return Err(invalid(
                "rebuilt batch could not merge every remaining member",
            ));
        }
        let drop = if let Some(drop) = &batch.pending {
            if drop.tip != tip {
                return Err(invalid("could not reproduce the pending drop tip"));
            }
            drop.clone()
        } else {
            self.verify_draft(&batch, &[&batch.tip]).await?;
            let trees = self.bus.trees().await?;
            let pr = self.current_member(removed).await?;
            let (receipt, mut source) = self
                .drop_receipt(&batch, &trees)
                .await?
                .ok_or_else(|| invalid("no independent receipt covers this batch drop"))?;
            if receipt.verdict(member) != Some(Verdict::Findings) {
                return Err(invalid(
                    "the current batch receipt has no findings on this member",
                ));
            }
            let tree = state::current_implementor(&trees, self.repo, removed.task)
                .ok_or_else(|| invalid("no current implementor found for the batch member"))?;
            if source.paths_proven {
                source.paths_proven = self
                    .prove_drop_paths(&git, &batch, removed, &retained, &tip, &mut source.overlaps)
                    .await?;
            }
            source.remaining_clean = retained
                .iter()
                .all(|m| receipt.verdict(&m.at) == Some(Verdict::Clean));
            let heading = format!(
                "[{}] Sent back: {}#{} at {}",
                self.settings.controller_runtime, self.repo, member.pr, member.head,
            );
            let body = format!(
                "{heading}\n\nBatch {id} (#{}), reviewed at `{}`. Fix the findings on this PR and send Ready for a focused single-PR re-review.\n",
                draft, source.tip,
            );
            let mut note = Note::new(
                self.settings.controller.clone(),
                tree.seat.clone(),
                Kind::Sendback,
                body,
            );
            note.repo = Some(self.repo.into());
            note.issue = removed.task;
            note.head = Some(member.head.clone());
            note.branch = Some(pr.branch);
            Drop {
                tip,
                member: member.clone(),
                source: Some(source),
                receipt_seq: receipt.seq,
                note,
                sent: false,
            }
        };
        let mut next = batch.after_drop(&drop);
        let trees = self.bus.trees().await?;
        next.reviewer_families = eligible_families(&trees, self.repo, &next.members)?;
        self.verify_draft(&batch, &[&batch.tip, &next.tip]).await?;
        self.verify_members(&batch.main, &next.members, false)
            .await?;
        let Some(lock) = lock else { return Ok(next) };
        let token = self.push_credential()?;
        if batch.pending.is_none() {
            self.current_member(removed).await?;
            batch.pending = Some(drop.clone());
            self.save(lock, &batch).await?;
        }
        if !drop.sent {
            self.sendback(lock, &batch, &drop).await?;
            batch
                .pending
                .as_mut()
                .expect("drop intent was recorded")
                .sent = true;
            self.save(lock, &batch).await?;
        }
        let branch = batch.branch(self.repo);
        let remote = train::history::branch_head(&url, &branch, self.gh.git_read_token()).await?;
        match remote.as_deref() {
            Some(at) if at == next.tip => (),
            Some(at) if at == batch.tip => {
                self.verify_draft(&batch, &[&batch.tip]).await?;
                self.verify_members(&batch.main, &next.members, false)
                    .await?;
                self.guard(lock).await?;
                git.push(&url, &branch, &batch.tip, &next.tip, token.as_deref())
                    .await?;
            }
            _ => return Err(invalid("batch branch changed during drop")),
        }
        let draft = self.verify_draft(&next, &[&next.tip]).await?;
        if draft.title != next.title() {
            self.verify_members(&batch.main, &next.members, false)
                .await?;
            self.guard(lock).await?;
            self.rename_draft(&next).await?;
        }
        self.save(lock, &next).await?;
        Ok(next)
    }

    async fn prove_drop_paths(
        &self,
        git: &Git,
        batch: &Batch,
        removed: &Member,
        retained: &[Member],
        new_tip: &str,
        overlaps: &mut BTreeSet<u64>,
    ) -> Result<bool> {
        let dropped = git.member_changes(&batch.main, removed).await?.paths;
        let rules = self.settings.gate_rules(self.repo);
        if dropped.is_empty()
            || dropped.iter().any(|path| {
                rules
                    .global_paths
                    .iter()
                    .any(|g| path.starts_with(g.as_bytes()))
            })
        {
            return Ok(false);
        }
        for m in retained {
            if !dropped.is_disjoint(&git.member_changes(&batch.main, m).await?.paths) {
                overlaps.insert(m.pr);
            }
        }
        let (old_tip, members) = git.integrate(batch.id, &batch.main, &batch.members).await?;
        if old_tip != batch.tip || members != batch.members {
            return Err(invalid("could not reproduce the old batch tip"));
        }
        Ok(git
            .changes(&old_tip, new_tip)
            .await?
            .paths
            .is_subset(&dropped))
    }
}

/// The members whose diff at their head is small ([`hgl_ai_config::github::is_small`] under
/// `limit`), with their changed lines: counted from Git for the exact head, so a head that
/// moved is counted again by the next `open`. Never refuses a member.
async fn small_members(
    git: &Git,
    main: &str,
    members: &[Member],
    limit: u64,
) -> Result<Vec<(u64, u64)>> {
    let mut counts = Vec::with_capacity(members.len());
    for member in members {
        let changes = git.member_changes(main, member).await?;
        counts.push((member.pr, changes.additions, changes.deletions));
    }
    Ok(small_among(&counts, limit))
}

/// The `(pr, additions, deletions)` rows that are small under `limit`, as (pr, changed lines).
fn small_among(counts: &[(u64, u64, u64)], limit: u64) -> Vec<(u64, u64)> {
    counts
        .iter()
        .filter(|(_, additions, deletions)| {
            hgl_ai_config::github::is_small(*additions, *deletions, limit)
        })
        .map(|(pr, additions, deletions)| (*pr, additions.saturating_add(*deletions)))
        .collect()
}

fn prefix(repo: &str) -> String {
    format!("landing.{repo}.batch-")
}

fn key(repo: &str, id: u64) -> String {
    format!("{}{id}", prefix(repo))
}

fn validate_repo(settings: &Settings, repo: &str) -> Result<()> {
    if repo != tier::LANDING_REPO || !settings.repos.iter().any(|r| r == repo) {
        return Err(invalid(
            "review batches require a repository with review-tier enforcement",
        ));
    }
    Ok(())
}

/// Read one numbered batch. A pending drop must be settled before its tip is used.
pub async fn read(bus: &Bus, repo: &str, id: u64) -> Result<Batch> {
    if repo != tier::LANDING_REPO || id == 0 {
        return Err(invalid("invalid batch repository or number"));
    }
    let entry = bus
        .state_get(&key(repo, id))
        .await?
        .ok_or_else(|| invalid("batch not found"))?;
    let batch: Batch =
        serde_json::from_str(&entry.value).map_err(|_| invalid("unreadable batch state"))?;
    let valid_sha = |sha: &str| hgl_ai_proto::check_head(sha).is_ok();
    if batch.id != id
        || !valid_sha(&batch.main)
        || !valid_sha(&batch.tip)
        || batch.members.is_empty()
        || batch.members.len() > 5
        || batch
            .members
            .iter()
            .any(|m| m.task == 0 || m.at.validate().is_err())
        || batch.members.windows(2).any(|w| w[0].pr >= w[1].pr)
    {
        return Err(invalid("invalid batch state"));
    }
    Ok(batch)
}

fn eligible_families(trees: &[TreeRecord], repo: &str, members: &[Member]) -> Result<Vec<Family>> {
    let mut authors = BTreeSet::new();
    for member in members {
        let families = state::author_families(trees, repo, member.task);
        if families.is_empty() {
            return Err(invalid(format!(
                "no author family recorded for #{}",
                member.pr
            )));
        }
        authors.extend(families);
    }
    let eligible: Vec<_> = Family::BUILTIN
        .iter()
        .copied()
        .filter(|f| !authors.contains(f))
        .collect();
    if eligible.is_empty() {
        return Err(invalid("no model family is independent of every member"));
    }
    Ok(eligible)
}

pub async fn open<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    repo: &str,
    mut members: Vec<MemberHead>,
    with_clean: Option<&str>,
    dry_run: bool,
) -> Result<Batch> {
    validate_repo(settings, repo)?;
    let with_clean = with_clean.map(clean::reason).transpose()?;
    members.sort_by_key(|m| m.pr);
    if !(3..=5).contains(&members.len()) || members.windows(2).any(|w| w[0].pr == w[1].pr) {
        return Err(invalid("give three to five distinct batch members"));
    }
    for member in &members {
        member.validate()?;
    }
    let service = Service {
        gh,
        settings,
        bus,
        repo,
    };
    if dry_run {
        return service.open(members, with_clean, None).await;
    }
    let lock = service.lock().await?;
    let result = service.open(members, with_clean, Some(&lock)).await;
    lock.release().await;
    result
}

pub async fn drop<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    repo: &str,
    id: u64,
    member: &MemberHead,
    dry_run: bool,
) -> Result<Batch> {
    validate_repo(settings, repo)?;
    member.validate()?;
    let service = Service {
        gh,
        settings,
        bus,
        repo,
    };
    if dry_run {
        return service.drop(id, member, None).await;
    }
    let lock = service.lock().await?;
    let result = service.drop(id, member, Some(&lock)).await;
    lock.release().await;
    result
}

#[cfg(all(test, feature = "integration-tests"))]
mod draft_title_tests;
#[cfg(test)]
mod tests;
