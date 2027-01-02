//! The lock, checkout, launch and completion of one task turn.
use crate::pin::Want;
use crate::{
    Env, Git, TaskFile, TreeError, Trees, ask, base, check_head,
    distil::document,
    elsewhere,
    job::{Item, Job},
    launch::{self, Run},
    limits::{Limits, MERGE_MAIN},
    note_checks::check_pass,
    note_send::{self, Cause, Outbox, Pass, TurnHandler},
    prepared::{self, Answer, Bridge},
    programs, prompt, record,
    redact::single_line,
    review::Kind,
    run_lock::{Idle, RunLock},
    soft_limit::Control,
    standing,
    target::{Ask, Choice, Named},
    way,
    work::{
        self, Checkpoint, Hits, MergeFor, Merged, Refused, Rules, Stamp, Successor, Unsent, Until,
        WorkRecord,
    },
};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::clock::{Clock as _, UtcClock};
use hgl_ai_kit::standby::lock::Lock;
use serde_json::{Value, json};
use std::{
    cell::RefCell, collections::BTreeMap, fs::File, io::Write, os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

pub(crate) mod follow;
pub(crate) mod probe;
mod test_writer;

// Tree admits the same user again for crash recovery. Fence concurrent
// deliveries before make, including the interval after the checkout lock
// drops but before free returns. Use the bridge account's state directory,
// independent of the invocation's cwd, request path or temporary directory.
pub(crate) fn claim_lock(env: &Env, key: &str) -> Result<Lock> {
    let file = open_lock(&state_dir(env)?.join(format!("{key}.lock")))?;
    Lock::acquire(file, false)?.context("in-use")
}

/// [`claim_lock`], held until every copy of the descriptor is closed: a child that is given
/// one keeps the claim after this process.
pub(crate) fn claim_lock_to_share(env: &Env, key: &str) -> Result<File> {
    let file = open_lock(&state_dir(env)?.join(format!("{key}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!("in-use"),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Put the turn's ID alone into the claim lock of a reader, before tree is asked. By it the
/// bridge knows that the task's locks say nothing of this turn (units/bridge, `claims.rs`).
fn name_turn(claim: &File, turn: &str) -> std::io::Result<()> {
    claim.set_len(0)?;
    std::os::unix::fs::FileExt::write_all_at(claim, turn.as_bytes(), 0)
}

pub(crate) fn state_dir(env: &Env) -> Result<PathBuf> {
    let dir = state_path(env)?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) fn state_path(env: &Env) -> Result<PathBuf> {
    let absolute = |name: &str| {
        env.get(std::ffi::OsStr::new(name))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let dir = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))
        .context("missing roles state directory")?
        .join("hgl-ai/roles");
    Ok(dir)
}

pub(crate) fn open_lock(path: &std::path::Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?)
}

impl Trees {
    pub fn head(&self) -> Result<String> {
        let head = self.rev(&self.checkout, "HEAD")?;
        check_head(&head)?;
        Ok(head)
    }
}

struct Checkout {
    _lock: File,
    dir: PathBuf,
    trees: Trees,
    file: TaskFile,
    meta: Value,
    rules: Rules,
    /// The forge's claimed branch (`doc.forge.branch.v1` or `request.mend.branch`), if known.
    claimed: Option<String>,
    /// The `tree make` user identity holding this turn's tree claim (`cmd.tree.set-branch.v1`).
    user: Value,
    /// Why the last round end made no commit, where that is no fault of the role.
    unmade: RefCell<Option<Unmade>>,
}

/// Why a round end is owed without a crash (hgl-ai#4242).
enum Unmade {
    /// Hygiene refused the files. The same tree is refused again.
    Refused(Hits),
    /// Another git held the checkout. The next round end can pass.
    Busy,
    /// The checkout or its journal is not as a round end needs it, and no turn has Git.
    Blocked,
    /// A file is over the size limit. The same tree is refused again.
    Oversized,
    /// The work does not contain the forge's claimed branch (hgl-ai#8803).
    BranchMismatch,
}

impl Checkout {
    /// Make the programs of landed main ready, before the prompt says which are there.
    fn programs(&self, env: &Env, j: &Job, limits: &Limits, session: &std::path::Path) {
        let own = [self.dir.as_path(), self.trees.checkout.as_path(), session];
        let _ = j
            .runnable
            .set(programs::prepare(env, j, limits, own, UtcClock.now()));
    }

    fn lock_primary(made: &Value, j: &Job, claimed: Option<String>, user: Value) -> Result<Self> {
        let meta = made["file"].clone();
        let file: TaskFile = serde_json::from_value(meta.clone())?;
        ensure!(
            file.repo == j.repo()
                && file.issue == j.issue()
                && (j.review.is_some() || (!file.review && file.branch.is_some()))
                && made["key"] == j.key()
                && file.branch.as_deref() != Some(""),
            "wrong tree"
        );
        check_head(&file.start)?;
        if let Some(create) = &j.create
            && create["kind"] == "pull-request"
        {
            ensure!(
                create["branch"] == meta["branch"],
                way::with("wrong pull request branch", &way::renew(&j.key()))
            );
        }
        let mut ck = Self::open(launch::task_dir(made)?, file, meta, j.review.is_none())?;
        ck.claimed = claimed;
        ck.user = user;
        Ok(ck)
    }

    fn paths(dir: PathBuf, create: bool) -> Result<(PathBuf, PathBuf)> {
        let root = dir.canonicalize()?;
        let (src, dir) = if root.join(".git").exists() {
            // Some tree implementations return the checkout itself. Keep
            // the journal and turn lock outside both the checkout and Git.
            let mut name = root
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("invalid checkout"))?
                .to_owned();
            name.push(".roles");
            let state = root.with_file_name(name);
            if create {
                match std::fs::create_dir(&state) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            match state.symlink_metadata() {
                Ok(meta) => ensure!(meta.is_dir(), "invalid role directory"),
                Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            (root, state)
        } else {
            let src = root.join("src");
            ensure!(
                src.symlink_metadata()?.is_dir(),
                "invalid checkout directory"
            );
            (src, root)
        };
        Ok((src, dir))
    }

    fn lock(dir: &std::path::Path) -> Result<File> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("roles-turn.lock"))?;
        lock.try_lock().map_err(|_| anyhow::anyhow!("in-use"))?;
        Ok(lock)
    }

    /// The checkout of the place at `dir`, with its lock. `writes`: a round end follows.
    fn open(dir: PathBuf, file: TaskFile, meta: Value, writes: bool) -> Result<Self> {
        let (src, dir) = Self::paths(dir, true)?;
        let trees = Trees::new(src, Git::default());
        let lock = Self::lock(&dir)?;
        if writes {
            trees.reclaim_step_locks(&dir)?;
        }
        Ok(Self {
            _lock: lock,
            dir,
            trees,
            file,
            meta,
            rules: Rules::new()?,
            claimed: None,
            user: Value::Null,
            unmade: RefCell::default(),
        })
    }

    fn journal<T>(&self, change: impl FnOnce(&mut WorkRecord) -> T) -> Result<T> {
        let _lock = work::WorkLock::take(&self.dir, work::LOCK_WAIT)?;
        let mut rec = work::read_work(&self.dir)?;
        let old = rec.clone();
        let out = change(&mut rec);
        if rec != old {
            work::write_work(&self.dir, &rec)?;
        }
        Ok(out)
    }

    /// The journal with an unanswered `prepared` settled, and who owes the round end that
    /// the turn pays. Where the bridge and the journal name two writers for it, the journal
    /// stays as it is.
    fn reconcile(&self, j: &Job) -> Result<(WorkRecord, Option<(String, String)>)> {
        let settled = self.journal(|rec| {
            let mut next = rec.clone();
            next.settle_successor(j.owed.as_ref());
            let owed = j.owed.as_ref();
            let debtor = owed.map(|o| next.debtor(o, &self.file.start)).transpose()?;
            *rec = next.clone();
            Ok::<_, String>((next, debtor))
        })?;
        settled.map_err(|why| anyhow::anyhow!(way::with(&why, &way::renew(&j.key()))))
    }

    /// Whether the checkout is at `head` on the task's branch.
    fn at(&self, head: &str) -> Result<bool> {
        let local = self.file.local().unwrap();
        Ok(self
            .trees
            .off_branch(&self.trees.checkout, local)?
            .is_none()
            && self.trees.head()? == head)
    }

    /// Merge the main of a conflict sent back, or bring the branch up to date where the
    /// turn begins or repairs the work.
    async fn merge(&self, env: &Env, j: &Job) -> Result<Option<prompt::Merge>> {
        let not = if let Some(base) = j.conflict() {
            let stale = |head: &str| j.stale_conflict(head);
            match self.trees.merge_conflict(&self.dir, base, &stale)? {
                Merged::Stale(why) => Some(prompt::Merge::Without(why)),
                Merged::No(why) => Some(prompt::Merge::Failed(base.to_owned(), why)),
                _ => None,
            }
        } else if self.trees.merging(&self.dir)?.is_none()
            && j.takes_main(&self.trees.head()?)
            && !self.has_unsent_pass(j)?
        {
            let why = self.take_main(env, MergeFor::Start).await?;
            why.map(prompt::Merge::Without)
        } else {
            None
        };
        let merge = match self.trees.merging(&self.dir)? {
            Some((base, conflicts)) => {
                let both = self.trees.both_changed(&base)?;
                Some(prompt::Merge::Waits(base, conflicts, both))
            }
            None => not,
        };
        Ok(merge)
    }

    /// Whether a pass at HEAD waits for its Ready. Then the turn begins without the newest
    /// main, which would make a head that no run has tested. A send-back wants a change.
    fn has_unsent_pass(&self, j: &Job) -> Result<bool> {
        let sent_back = |i: &Item| i.note["env"]["kind"] == "note.sendback";
        let pass = work::read_work(&self.dir)?.pass(&self.trees.head()?);
        Ok(pass.is_some_and(|p| p.unsent.is_some()) && !j.items().iter().any(sent_back))
    }

    /// The run that was shown the merge ended well: what it left is its resolution, also
    /// where it changed nothing.
    fn accept_merge(&self) -> Result<()> {
        self.journal(|rec| {
            if let Some(merging) = &mut rec.merging {
                merging.accepted = merging.shown;
            }
        })
    }

    /// Merge the tip of origin's main (hgl-ai#3793), else say why the branch goes on
    /// without it. Only a fault of the checkout is an error.
    async fn take_main(&self, env: &Env, purpose: MergeFor) -> Result<Option<String>> {
        if let Some(off) = Limits::read(env).off(&MERGE_MAIN) {
            return Ok(Some(off));
        }
        let tip = match self.trees.main_tip().await {
            Ok(tip) => tip,
            Err(e) => {
                let why = self.trees.diagnostic(&e.to_string());
                return Ok(Some(format!("it could not be fetched ({why})")));
            }
        };
        Ok(match self.trees.merge_main(&self.dir, &tip, purpose)? {
            Merged::Yes => None,
            Merged::No(why) | Merged::Stale(why) => {
                Some(format!("{tip} was not merged, because {why}"))
            }
        })
    }

    /// The forge's claimed branch where it differs from the checkout's registered branch.
    fn mend_target(&self) -> Option<String> {
        let target = self.claimed.as_deref()?;
        (self.file.branch.as_deref() != Some(target)).then(|| target.to_owned())
    }

    /// Register `target_branch` via `cmd.tree.set-branch.v1` using this turn's active claim,
    /// then update the in-memory metadata and `work.json`.
    async fn register_branch(
        &mut self,
        env: &Env,
        j: &Job,
        target_branch: &str,
        head: &str,
    ) -> Result<()> {
        let old_local = self.file.local().map(str::to_owned);
        if self.file.branch.as_deref() != Some(target_branch) {
            let req = json!({
                "key": j.key(),
                "branch": target_branch,
                "user": self.user,
            });
            let reply = launch::request(
                env,
                "hgl-ai",
                &["tree", "set-branch"],
                &req,
                &self.trees.git.stop,
            )
            .await
            .map_err(|e| anyhow::anyhow!("tree set-branch failed: {e}"))?;
            ensure!(
                reply["key"] == j.key() && reply["branch"] == target_branch,
                "tree set-branch returned another tree or branch"
            );
            self.file.branch = Some(target_branch.to_owned());
            self.file.local_branch = None;
            self.meta["branch"] = json!(target_branch);
        }
        self.trees
            .finish_mend_work(&self.dir, old_local.as_deref(), target_branch, head)?;
        Ok(())
    }

    /// Push a clean checkout whose branch differs from `target_branch` to `target_branch`,
    /// switch to it and register it. Refuses without switching when dirty or divergent.
    async fn mend_push(
        &mut self,
        env: &Env,
        j: &Job,
        expected_head: Option<&str>,
        target_branch: &str,
    ) -> std::result::Result<(), String> {
        let head = match expected_head {
            Some(head) => head.to_owned(),
            None => self.trees.head().map_err(|e| e.to_string())?,
        };
        let outcome = self
            .trees
            .mend_git(&self.dir, &self.file, expected_head, target_branch)
            .await
            .map_err(|e| e.to_string())?;
        match outcome {
            crate::mend::Outcome::Mended => self
                .register_branch(env, j, target_branch, &head)
                .await
                .map_err(|e| e.to_string()),
            crate::mend::Outcome::NotContaining {
                head,
                remote_head,
                branch,
            } => {
                self.unmade.replace(Some(Unmade::BranchMismatch));
                Err(crate::mend::Outcome::not_containing_reason(
                    &head,
                    &branch,
                    &remote_head,
                ))
            }
            crate::mend::Outcome::WrongHead { actual, expected } => {
                self.unmade.replace(Some(Unmade::BranchMismatch));
                Err(format!(
                    "checkout HEAD {actual} differs from expected head {expected}; nothing was switched or pushed"
                ))
            }
            crate::mend::Outcome::Dirty(why)
            | crate::mend::Outcome::PushFailed(why)
            | crate::mend::Outcome::SwitchFailed(why) => {
                self.unmade.replace(Some(Unmade::BranchMismatch));
                Err(why)
            }
        }
    }

    /// The round end of a turn that asks for Ready: the work's commit, then main
    /// where it moved and merges cleanly, then one push. The build, the Ready and the
    /// review are all at that head. A head with a pass for `choice` stays as it is.
    async fn ready_end(
        &mut self,
        env: &Env,
        j: &Job,
        start: &str,
        choice: &Choice,
    ) -> (Value, bool) {
        let (end, committed) = self.round_end(start, Until::Commit).await;
        if end.get("refusal").is_some() {
            return (end, committed);
        }
        if let Ok(head) = self.trees.head()
            && let Ok(ReadyAtHead::Passed(..)) = self.plan_ready(j, &head, choice, vec![])
        {
            return self.round_end_for(env, j, start, Until::Push, &[]).await;
        }
        let why = match self.take_main(env, MergeFor::Ready).await {
            Ok(None) => {
                let (end, committed) = self.round_end_for(env, j, start, Until::Push, &[]).await;
                if committed {
                    return (end, committed);
                }
                end["refusal"].to_string()
            }
            Ok(Some(why)) => why,
            Err(e) => e.to_string(),
        };
        tracing::warn!("Ready goes on without the newest main: {why}");
        // A merge without its commit is nobody's work. One with it in the journal stays, and
        // the step below finishes it.
        if let Err(e) = self.trees.drop_merge(&self.dir) {
            let why = format!("the merge of main could not be undone: {e}");
            let end = self.ended(start, end["head"].as_str(), Some(why), true);
            return (end, committed);
        }
        self.round_end_for(env, j, start, Until::Push, &[]).await
    }

    /// Round end that mends a clean mismatched checkout to the forge's claimed branch before
    /// pushing (`hgl-ai#8803`). A dirty or refused commit stays untouched.
    async fn round_end_for(
        &mut self,
        env: &Env,
        j: &Job,
        start: &str,
        until: Until,
        pins: &[Want],
    ) -> (Value, bool) {
        if until == Until::Push
            && let Some(target) = self.mend_target()
        {
            let (end, committed) = self.round_end_with(start, Until::Commit, pins).await;
            if end.get("refusal").is_some() || !committed {
                return (end, committed);
            }
            let head = end["head"].as_str().unwrap_or(start).to_owned();
            let refusal = self.mend_push(env, j, Some(&head), &target).await.err();
            return (self.ended(start, Some(&head), refusal, true), true);
        }
        self.round_end_with(start, until, pins).await
    }

    async fn round_end(&self, start: &str, until: Until) -> (Value, bool) {
        self.round_end_with(start, until, &[]).await
    }

    /// `pins` are what a pin updater's commit sets, and all that it takes.
    async fn round_end_with(&self, start: &str, until: Until, pins: &[Want]) -> (Value, bool) {
        let mut committed = None;
        let step = async || {
            let (dir, file, rules) = (&self.dir, &self.file, &self.rules);
            self.trees
                .tracked_step(dir, file, (None, pins), rules, until, &mut committed)
                .await
        };
        let result = work::while_busy(&self.trees.git.stop, step).await;
        let refusal = match &result {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        self.unmade.replace(match result {
            Ok(Err(Refused::Hygiene(hits))) => Some(Unmade::Refused(hits)),
            Ok(Err(Refused::Busy(_))) | Err(TreeError::Busy(_)) => Some(Unmade::Busy),
            Ok(Err(Refused::Blocked(_))) => Some(Unmade::Blocked),
            Ok(Err(Refused::Size(_))) => Some(Unmade::Oversized),
            _ => None,
        });
        let end = self.ended(start, committed.as_deref(), refusal, until == Until::Push);
        (end, committed.is_some())
    }

    /// The owed round end whose commit is known: only its push is left.
    async fn push_end(&mut self, env: &Env, j: &Job, start: &str, committed: &str) -> Value {
        if let Some(target) = self.mend_target() {
            let refusal = self.mend_push(env, j, Some(committed), &target).await.err();
            return self.ended(start, Some(committed), refusal, true);
        }
        let pushed = self
            .trees
            .push_checkpoint(&self.dir, &self.file, committed)
            .await;
        let blocked = matches!(pushed, Ok(Err(Refused::Blocked(_))));
        self.unmade.replace(blocked.then_some(Unmade::Blocked));
        let refusal = match pushed {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        self.ended(start, Some(committed), refusal, true)
    }

    fn ended(
        &self,
        start: &str,
        committed: Option<&str>,
        mut refusal: Option<String>,
        push: bool,
    ) -> Value {
        // A pre-commit refusal has no end_head. Use the prior link for
        // the required round_end.head, never an unrelated checkout HEAD.
        let head = committed.unwrap_or(start);
        let range = format!("{start}..{head}");
        let commits = match self.trees.git.run(
            &self.trees.checkout,
            ["rev-list", "--reverse", "--first-parent", &range],
        ) {
            Ok(raw) => raw.lines().map(str::to_string).collect::<Vec<_>>(),
            Err(e) => {
                refusal.get_or_insert_with(|| e.to_string());
                vec![]
            }
        };
        if push
            && refusal.is_none()
            && let Err(e) = self.clear_active()
        {
            refusal = Some(e.to_string());
        }
        let mut end = json!({"head":head,"commits":commits,"branch":"task","pushed":push && refusal.is_none()});
        if let Some(why) = refusal {
            end["refusal"] = json!(single_line(&why, 512));
        }
        end
    }
    /// Before a new session starts: what an earlier one of its name was given is void.
    fn forget_given(&self, j: &Job) -> Result<()> {
        if j.resume().is_none() {
            self.journal(|rec| rec.given.remove(&j.session_name()))?;
        }
        Ok(())
    }
    /// Keep which comments the run's prompt showed its session, once the run ended well.
    /// Without that a later turn shows them again. `shown` are the texts actually included
    /// in the fitted prompt.
    fn keep_given(&self, j: &Job, run: &Run, control: &Control<'_>, shown: Option<&work::Given>) {
        // A control seat has no rounds, and no prompt of it chooses by this.
        let reads = j.review.as_ref().is_none_or(|r| r.kind == Kind::Review);
        let well = run.launched && run.error.is_none() && !run.quota && control.ended().is_none();
        let Some(shown) = shown.filter(|_| j.thread.is_some() && reads && well) else {
            return;
        };
        let kept = self.journal(|rec| {
            let given = rec.given.entry(j.session_name()).or_default();
            given.extend(shown.iter().map(|(k, v)| (k.clone(), v.clone())));
        });
        if let Err(e) = kept {
            tracing::warn!("the next turn shows the task's comments again: {e}");
        }
    }
    /// The builder's record of the build that `item` tested, null where it cannot be read.
    async fn build_of(&self, item: &Item, control: &mut Control<'_>) -> Value {
        if let (Some(bridge), Some(id)) =
            (control.bridge.clone(), item.note["body"]["build"].as_str())
        {
            let name = format!("doc.builder.build.{id}");
            match control.step(document(&bridge, &name)).await {
                Ok(record) => return record,
                Err(e) => tracing::warn!("a result is shown without the build's record: {e}"),
            }
        }
        Value::Null
    }
    /// The line of each Ready result on the steps for another platform, by the note's place.
    async fn elsewhere(&self, j: &Job, control: &mut Control<'_>) -> BTreeMap<u64, String> {
        let mut lines = BTreeMap::new();
        for item in j.items().iter().filter(|i| elsewhere::is_result(i)) {
            if control.ended().is_some() {
                break;
            }
            let build = self.build_of(item, control).await;
            lines.extend(elsewhere::of(&self.trees, item, &build).map(|line| (item.seq, line)));
        }
        lines
    }
    /// Keep the record of the pass for the author, whose session never sees this turn, and
    /// the pass itself for a later Ready at its head. Without the build's own record its
    /// steps have no time. Both end with the line on the steps that the run's platform left out.
    async fn keep_pass(&self, item: &Item, head: &str, control: &mut Control<'_>) -> Result<Pass> {
        let mut pass = Pass::of(item, head)?;
        let build = self.build_of(item, control).await;
        if pass.unit.is_none() && build["id"] == pass.build.as_str() {
            pass.unit = build["unit"].as_str().map(str::to_owned);
        }
        let mut text = note_send::passed(item, &build);
        if let Some(line) = elsewhere::of(&self.trees, item, &build) {
            for shown in [&mut text, &mut pass.result] {
                *shown = format!("{shown}\n{line}");
            }
        }
        let kept = self.journal(|rec| {
            rec.passed = Some((head.to_owned(), text));
            rec.pass = Some(pass.clone());
        });
        if let Err(e) = kept {
            tracing::warn!("the passing run is not kept for the author: {e}");
        }
        Ok(pass)
    }
    /// The pass of an earlier turn whose Ready is unsent, where this turn brings the order
    /// that asked for it again, no writer began since, and the forge has all of the work.
    async fn unsent_pass(&self, j: &Job, head: &str) -> Option<Pass> {
        let kept = work::read_work(&self.dir).ok()?;
        let pass = kept.pass(head).filter(|pass| pass.unsent.is_some())?;
        let waits = !ask::waiting(j, &Outbox::default(), &kept).is_empty();
        if waits || j.items().len() != 1 || j.order()? != kept.ready_order? {
            return None;
        }
        match self.trees.check_ready(&self.dir, &self.file, head).await {
            Ok(()) => Some(pass),
            Err(why) => {
                tracing::warn!("the Ready of an earlier pass is not sent: {why}");
                None
            }
        }
    }
    /// Why the kept `pass` counts no more, if so, by the records as they are now. A direct
    /// invocation has no records to read.
    async fn replaced(&self, pass: &Pass, control: &mut Control<'_>) -> Result<Option<String>> {
        let Some(bridge) = control.bridge.clone() else {
            return Ok(None);
        };
        let read = async |name: String| document(&bridge, &name).await;
        let asked = standing::replaced(read, pass);
        control.step(asked).await
    }
    /// Drop the kept pass of `head` where it counts no more, so that a Ready there asks for a
    /// build. One whose records cannot be read stays: [`Self::pass_waits`] asks again.
    async fn drop_replaced(&self, head: &str, control: &mut Control<'_>) {
        let kept = work::read_work(&self.dir).ok();
        let Some(pass) = kept.and_then(|kept| kept.pass(head)) else {
            return;
        };
        let dropped = match self.replaced(&pass, control).await {
            Ok(None) => return,
            Ok(Some(why)) => {
                tracing::warn!("the kept pass of {head} is dropped: {why}");
                self.journal(|rec| rec.pass = None)
            }
            Err(e) => Err(e),
        };
        if let Err(e) = dropped {
            tracing::warn!("the kept pass of {head} is not settled: {e}");
        }
    }
    /// Check the review's size for a Ready with `pass`, by the rules as they are now, and that
    /// the run of one that the journal `kept` still counts. Some: why that could not be
    /// checked, which the journal keeps with the pass and the words that are new. Once it is
    /// checked the pass waits no more, so no later turn sends a Ready that was stated as
    /// refused.
    async fn pass_waits(
        &self,
        env: &Env,
        j: &Job,
        (pass, kept): (&Pass, bool),
        said: Option<&note_send::Said>,
        control: &mut Control<'_>,
    ) -> Result<Option<String>> {
        let limits = self.limits_now(env, j, true, control).await;
        let checked =
            crate::review::check_review_size(&self.trees, &pass.head, limits, control).await;
        let mut why = match &checked {
            Err(e) if e.is::<crate::review::Unchecked>() => Some(single_line(&e.to_string(), 4096)),
            _ => None,
        };
        // The bridge has just proved a pass that this turn brought.
        if kept && checked.is_ok() {
            match self.replaced(pass, control).await {
                Ok(None) => {}
                Ok(Some(gone)) => {
                    self.journal(|rec| rec.pass = None)?;
                    anyhow::bail!("{gone}, so its pass counts no more: ask for Ready again");
                }
                Err(e) => {
                    let e = format!("Cannot check whether run {} still counts: {e}", pass.run);
                    why = Some(single_line(&e, 4096));
                }
            }
        }
        ensure!(control.ended().is_none(), "ended before Ready");
        // One that no later turn can send is refused, and the journal stays as it is.
        if let (Some(why), Some(_)) = (&why, said) {
            sole_order(j).map_err(|e| not_kept(why, &e))?;
        }
        self.journal(|rec| {
            if let Some(said) = said.filter(|_| why.is_some()) {
                keep_words(rec, j, &pass.head, said.clone());
            }
            rec.pass = Some(Pass {
                unsent: why.clone(),
                ..pass.clone()
            });
        })?;
        if let Some(why) = why {
            tracing::warn!("the Ready of run {} is not sent yet: {why}", pass.run);
            return Ok(Some(why));
        }
        checked.map(|()| None)
    }
    fn clear_active(&self) -> Result<()> {
        self.journal(|rec| {
            if let Some(writer) = rec.active.take() {
                rec.wrote = Some(writer);
            }
        })
    }
    /// Ask the bridge for leave to write, where the turn has one, and name the writer in the
    /// journal *before* anything is written. Some: why the turn may not.
    async fn prepare_writer(
        &self,
        j: &Job,
        prepared: &Value,
        next: &Successor,
        control: &mut Control<'_>,
    ) -> Result<Option<String>> {
        if control.bridge.is_some() {
            // The bridge can save the turn and its answer be lost, so the journal has it first.
            self.journal(|rec| rec.successor = Some(next.clone()))?;
            let answer = control.prepare(prepared).await;
            if matches!(answer, Answer::Refused(_))
                && let Err(e) = self.journal(|rec| rec.successor = None)
            {
                tracing::warn!("a refused writer stays in the journal: {e}");
            }
            if let Some(why) = answer.denied() {
                return Ok(Some(why));
            }
        }
        self.journal(|rec| {
            rec.successor = None;
            rec.activate(next.clone());
            if let Some(unsent) = rec.unsent.take() {
                rec.untold = Some(unsent.said.headline);
            }
            if let Some(order) = j.order() {
                rec.order = Some(order);
            }
        })?;
        Ok(None)
    }
    /// The Ready that an earlier turn asked for and could not send:
    /// only where this turn brings that turn's order again and the forge has all of its work.
    async fn unsent(&self, j: &Job, head: &str) -> Option<(Unsent, ReadyAtHead)> {
        let kept = work::read_work(&self.dir).ok()?;
        // The turn that kept it can have withdrawn a question, and the word not gone out.
        let waits = !ask::waiting(j, &Outbox::default(), &kept).is_empty();
        let unsent = kept.unsent?;
        if waits || j.items().len() != 1 || j.order()? != unsent.order {
            return None;
        }
        match self
            .check_ready(j, head, &unsent.build, &unsent.said.text)
            .await
        {
            Ok(ready) => Some((unsent, ready)),
            Err(why) => {
                tracing::warn!("the Ready of an earlier turn is not sent: {why}");
                None
            }
        }
    }
    /// The review's limits by the rules as the bridge gives them now. `known`: labels that the
    /// rules need for this task have to be known, as they choose the reviewers.
    async fn limits_now(
        &self,
        env: &Env,
        j: &Job,
        known: bool,
        control: &mut Control<'_>,
    ) -> Result<crate::review::ReviewLimits> {
        let rules = crate::lines::rules(control).await;
        let rules = rules.map_err(|e| e.to_string());
        self.review_limits(env, j, &rules, known, control).await
    }

    /// Keep the Ready for the turn that brings this turn's order again. [`Self::unsent`] sends
    /// it for an order that comes alone, so no other request can keep one.
    fn keep_unsent(&self, j: &Job, build: Choice, said: note_send::Said) -> Result<()> {
        let order = sole_order(j)?;
        self.journal(|rec| rec.unsent = Some(Unsent { order, build, said }))
    }

    async fn review_limits(
        &self,
        env: &Env,
        j: &Job,
        rules: &Result<Value, String>,
        known: bool,
        control: &mut Control<'_>,
    ) -> Result<crate::review::ReviewLimits> {
        // A direct invocation has no farm rules or coordinator to send Ready to.
        let Some(bridge) = control.bridge.clone() else {
            return Ok(crate::review::ReviewLimits::default());
        };
        let rules = rules.as_ref().map_err(|why| RulesUnread(why.clone()))?;
        ensure!(control.ended().is_none(), "ended before Ready");
        let mut task = crate::review::ReviewTask {
            repo: j.repo(),
            issue: j.issue(),
            class: prompt::task_class(j, &self.meta),
            author_family: &j.binding.family,
            labels: None,
        };
        let needed = crate::review::needs_review_labels(rules, &task)?;
        let state = if needed {
            let token = hgl_ai_kit::hub::key_token(j.repo()).map_err(anyhow::Error::msg)?;
            let key = format!("doc.state.task.{token}.{}", j.issue());
            control
                .step(document(&bridge, &key))
                .await
                .context("Cannot check review size for Ready without task state")?
        } else {
            Value::Null
        };
        task.labels = state["labels"].as_array().map(Vec::as_slice);
        ensure!(
            !(known && needed && task.labels.is_none()),
            "Cannot check review size for Ready: the labels of the task are not known yet"
        );
        crate::review::ready_limits(env, rules, &j.binding.host, &task)
    }

    /// Check the review's size for a Ready. Some: why it has to wait. [`Self::pass_waits`] keeps
    /// one with a pass, and the caller any other. `limits` are those of the turn's start: they
    /// are read now where it has none, or where a gap of the rules can be over.
    async fn ready_waits(
        &self,
        env: &Env,
        j: &Job,
        (head, ready): (&str, &ReadyAtHead),
        said: &note_send::Said,
        limits: Option<Result<crate::review::ReviewLimits>>,
        control: &mut Control<'_>,
    ) -> Result<Option<String>> {
        if let ReadyAtHead::Passed(pass, _) = ready {
            let pass = (&**pass, true);
            return self.pass_waits(env, j, pass, Some(said), control).await;
        }
        let limits = match limits {
            Some(limits) if rules_unread(&limits).is_none() => limits,
            _ => self.limits_now(env, j, false, control).await,
        };
        if let Some(why) = rules_unread(&limits) {
            return Ok(Some(why));
        }
        crate::review::check_review_size(&self.trees, head, limits, control).await?;
        Ok(None)
    }

    async fn check_ready(
        &self,
        j: &Job,
        head: &str,
        choice: &Choice,
        author: &str,
    ) -> Result<ReadyAtHead, String> {
        self.trees.check_ready(&self.dir, &self.file, head).await?;
        let remarks = self
            .trees
            .check_merge_loss(head, &self.file.start, author)
            .await
            .map_err(|e| e.to_string())?;
        for remark in &remarks {
            tracing::warn!("Merge loss check: {remark}");
        }
        self.plan_ready(j, head, choice, remarks)
            .map_err(|e| e.to_string())
    }

    fn plan_ready(
        &self,
        j: &Job,
        head: &str,
        choice: &Choice,
        remarks: Vec<String>,
    ) -> Result<ReadyAtHead> {
        let pass = work::read_work(&self.dir)?.pass(head);
        ReadyAtHead::plan(j, remarks, pass, || choice.at(&self.trees, head))
    }

    /// The build that the author asked for in this turn, at the pushed `head`, once the
    /// journal has it. None: that very build has no answer yet.
    fn trial(
        &self,
        j: &Job,
        head: &str,
        wanted: &crate::run_build::Wanted,
    ) -> Result<Option<Value>> {
        let rec = work::read_work(&self.dir)?;
        let (commit, at) =
            crate::run_build::commit_of(&self.trees, wanted, head, rec.main.as_deref())?;
        let id = note_send::new_build_id();
        let target =
            |choice: &Choice, named: Named| choice.trial_at(&self.trees, &commit, j.repo(), named);
        let of = (commit.as_str(), at);
        let made = crate::run_build::request(j, rec.build.as_ref(), wanted, of, id, target)?;
        let Some((message, asked)) = made else {
            return Ok(None);
        };
        self.journal(|rec| rec.build = Some(asked))?;
        Ok(Some(message))
    }

    fn send_ready(
        &self,
        j: &Job,
        head: &str,
        ready: ReadyAtHead,
        said: note_send::Said,
    ) -> Result<Value> {
        let (warnings, text, pr) = self.journal(|rec| {
            rec.unsent = None;
            rec.untold = None;
            // This Ready takes the place of one that waits to go out with a pass.
            rec.settle_pass();
            let (warnings, text) = keep_words(rec, j, head, said.clone());
            (warnings, text, rec.pr)
        })?;
        let stamped = |cause: &Cause<'_>, remarks: &[String]| {
            let branch = self.file.branch.as_deref();
            let branch = branch.context("the task has no branch")?;
            let (text, headline) = (Some(text.as_str()), Some(said.headline.as_str()));
            let ready = note_send::stamp_ready(j, cause, branch, head, text, headline);
            Ok(with_merge_remarks(ready, remarks))
        };
        match ready {
            ReadyAtHead::Build(build) => Ok(note_send::ready_build(
                j,
                head,
                &note_send::new_build_id(),
                build,
                warnings.as_deref(),
            )),
            ReadyAtHead::Passed(pass, remarks) => stamped(&Cause::Pass(&pass), &remarks),
            ReadyAtHead::Pushed(remarks) => stamped(&Cause::Pushed(pr), &remarks),
        }
    }
    /// The Ready of a pin updater at `head`, its round end. None: main has all of the branch,
    /// so the pins are there and a pull request would be empty (hgl-ai#3081).
    async fn pin_ready(&self, j: &Job, head: &str) -> Result<Option<Value>> {
        self.trees
            .check_pins(&self.file, head)
            .await
            .map_err(anyhow::Error::msg)?;
        if !self.trees.beyond_main(head).await? {
            return Ok(None);
        }
        let remarks = self
            .trees
            .check_merge_loss(head, &self.file.start, "")
            .await?;
        let branch = self
            .file
            .branch
            .as_deref()
            .context("the task has no branch")?;
        Ok(Some(with_merge_remarks(
            note_send::pin_ready(j, branch, head),
            &remarks,
        )))
    }
    /// `prepared.checkpoint`: the owed round end, with the handoff of the turn that owed it.
    fn checkpoint(&self, j: &Job, writer: &str, end: &Value) -> Value {
        let mut checkpoint = end.clone();
        checkpoint.as_object_mut().unwrap().remove("branch");
        checkpoint["handoff"] = self.handoff(j, end, json!(j.asked()));
        checkpoint["handoff"]["role"]["turn"] = json!(writer);
        checkpoint
    }
    /// The result of a turn that did not get to act: at most the recovery that it made.
    fn held_back(
        &self,
        j: &Job,
        mut result: Value,
        mut draft: record::Draft,
        start: &str,
        why: &str,
        control: &Control<'_>,
    ) -> Value {
        if let Some((why, ending)) = control.ended() {
            fail(j, &mut result, &why, Some(ending));
        } else {
            result["outcome"] = "prep-failed".into();
            result["why"] = json!(single_line(why, 512));
        }
        if let Some(end) = result.get("owed_end") {
            draft.round_end(end, true);
            result["handoff"] = self.handoff(j, end, json!(j.asked()));
        }
        draft.finish(j, &mut result, start, &self.dir, None);
        result
    }
    fn handoff(&self, j: &Job, end: &Value, asked: Value) -> Value {
        let mut role =
            json!({"turn":j.turn_id,"head":end["head"],"commits":end["commits"],"asked":asked});
        // For the task's next host: its tree has no record of this branch. A test writer's or
        // a debugger's checkout is a copy, on a probe branch.
        if !j.test_writer()
            && !j.debugs()
            && let Some(branch) = &self.file.branch
        {
            role["branch"] = json!(branch);
            role["host"] = json!(j.binding.host);
        }
        if end["pushed"] != true {
            role["owed"] = true.into();
            role["head"] = json!(
                work::read_work(&self.dir)
                    .ok()
                    .and_then(|r| r.pushed)
                    .or_else(|| j.handoff.as_ref()?.get("record")?["role"]["head"]
                        .as_str()
                        .map(str::to_string))
                    .unwrap_or_else(|| self.file.start.clone())
            );
        }
        json!({"role":role})
    }
}

fn not_kept(why: &str, e: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{why}. The Ready is not kept: {e}")
}

/// The order that sends a Ready of this turn later, when it comes again. It has to be the
/// turn's only request.
fn sole_order(j: &Job) -> Result<String> {
    let order = j.order().filter(|_| j.items().len() == 1);
    order.context("the request of this turn cannot send it later")
}

/// Keep the author's words for the Readys at `head`. Gives the formatter's diagnostics there
/// and the text with them and with the results of `run-build --at`.
fn keep_words(
    rec: &mut WorkRecord,
    j: &Job,
    head: &str,
    said: note_send::Said,
) -> (Option<String>, String) {
    let mut text = said.text;
    let warnings = rec.format_errors(head).map(str::to_owned);
    if let Some(errors) = &warnings {
        text.push_str("\n\nTurn-end formatter diagnostics\n");
        text.push_str(errors);
    }
    text.push_str(&crate::run_build::shown(&rec.shown, head));
    rec.ready = Some((head.to_owned(), text.clone()));
    rec.ready_order = j.order();
    rec.headline = Some((head.to_owned(), said.headline));
    (warnings, text)
}

enum ReadyAtHead {
    Build(Value),
    Pushed(Vec<String>),
    /// The release tests passed at this head already: only the words are new.
    Passed(Box<Pass>, Vec<String>),
}

impl ReadyAtHead {
    /// `pass` is the kept one at the head, and `build` gives the Ready build there.
    fn plan(
        j: &Job,
        remarks: Vec<String>,
        pass: Option<Pass>,
        build: impl FnOnce() -> Result<Value>,
    ) -> Result<Self> {
        let build = (!j.ready_on_push()).then(build).transpose()?;
        Ok(match (pass, build) {
            (Some(pass), build) if build.as_ref().is_none_or(|b| pass.covers(b)) => {
                Self::Passed(Box::new(pass), remarks)
            }
            (_, Some(build)) => Self::Build(build),
            (_, None) => Self::Pushed(remarks),
        })
    }
}

#[cfg(test)]
const RUN: &str = "20261229-195000-00000a";
#[cfg(test)]
const BUILD: &str = "20261229-194527-000001";

#[cfg(test)]
#[test]
fn a_ready_at_a_passed_head_needs_a_build_only_for_another_target() {
    let job = Job::parse(&crate::job::example("assign")).unwrap();
    let head = "a".repeat(40);
    let item = |id: &str| Item {
        seq: 1,
        delivery: 1,
        note: json!({"env":{"kind":"note.test"},"body":{"id":id,"build":BUILD,
            "unit":"demo","platform":"macos","arch":"aarch64","kind":"release","status":"pass"}}),
        matched: None,
    };
    let pass = Pass::of(&item(RUN), &head).unwrap();
    assert!(Pass::of(&item("run-1"), &head).is_err());
    let linux = json!({"unit":"demo","platform":"linux","arch":"x86_64"});
    let mut either = linux.clone();
    either["ready_alternatives"] = json!([{"platform":"macos","arch":"aarch64"}]);
    for (wanted, passed) in [
        (json!({"unit":"demo"}), true),
        (json!({"unit":"demo","platform":"macos"}), true),
        // The builder refuses a wrong unit, which no old pass may hide.
        (json!({"unit":"repository"}), false),
        (
            json!({"unit":"other","platform":"macos","arch":"aarch64"}),
            false,
        ),
        (either, true),
        (linux, false),
        (
            json!({"unit":"demo","platform":"macos","arch":"x86_64"}),
            false,
        ),
    ] {
        let build = || Ok(wanted.clone());
        let planned = ReadyAtHead::plan(&job, vec![], Some(pass.clone()), build).unwrap();
        let sends = matches!(planned, ReadyAtHead::Passed(..));
        assert_eq!(sends, passed, "{wanted}");
    }
    let mut unknown = pass.clone();
    unknown.unit = None;
    assert!(!unknown.covers(&json!({"unit":"demo"})));

    // The journal gives it at its own head alone, and none by the text of an older one.
    let text = format!("Test run {RUN} (pass)");
    let mut kept: WorkRecord = serde_json::from_value(json!({"passed":[head, text]})).unwrap();
    assert!(kept.passed(&head).is_some() && kept.pass(&head).is_none());
    kept.pass = Some(pass);
    kept.pr = Some(40);
    let kept: WorkRecord = serde_json::from_value(json!(kept)).unwrap();
    assert!(kept.pass(&"b".repeat(40)).is_none());
    let pass = kept.pass(&head).unwrap();
    assert_eq!(
        (pass.run.as_str(), pass.build.as_str(), pass.pr),
        (RUN, BUILD, Some(40))
    );
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn a_ready_rule_selects_what_goes_out_after_push() {
    let mut request = crate::job::example("assign");
    let build = || Ok(json!({"unit":"repository"}));
    for flow in [
        None,
        Some(json!({"id":"default","rev":7,"needs":["tested-alone"]})),
    ] {
        if let Some(flow) = flow {
            request["flow"] = flow;
        }
        let job = Job::parse(&request).unwrap();
        let ReadyAtHead::Build(body) = ReadyAtHead::plan(&job, vec![], None, build).unwrap() else {
            panic!("Ready must wait for the release tests");
        };
        let head = "a".repeat(40);
        let id = "20261229-194527-000001";
        let ask = note_send::ready_build(&job, &head, id, body, None);
        assert_eq!(ask["kind"], "req.builder.run");
        assert_eq!(ask["body"]["id"], id);
        assert_eq!(ask["body"]["test"], json!({"release":true}));

        let pass = crate::job::Item {
            seq: 1,
            delivery: 1,
            note: json!({"env":{"kind":"note.test"},"body":{
                "id":RUN,"build":BUILD,"kind":"release","status":"pass"}}),
            matched: None,
        };
        let pass = Pass::of(&pass, &head).unwrap();
        let cause = Cause::Pass(&pass);
        let ready = note_send::stamp_ready(&job, &cause, "task", &head, None, None);
        assert_eq!(ready["body"].get("rule"), request.get("flow"));
        assert_eq!(ready["body"]["tested"], json!({"run":RUN,"build":BUILD}));
        assert!(
            ready["body"]["text"]
                .as_str()
                .unwrap()
                .contains("Release tests passed")
        );
    }
    request["flow"] = json!({"id":"stack","rev":8,"needs":[]});
    let job = Job::parse(&request).unwrap();
    let planned = ReadyAtHead::plan(&job, vec![], None, || panic!("no build should be selected"));
    assert!(matches!(planned.unwrap(), ReadyAtHead::Pushed(_)));
    let head = "b".repeat(40);
    let ready = note_send::stamp_ready(
        &job,
        &Cause::Pushed(Some(19)),
        "topic",
        &head,
        Some("Checked the feature."),
        Some("Use the feature."),
    );
    assert_eq!(ready["kind"], "evt.roles.ready");
    assert_eq!(ready["about"]["head"], head);
    assert_eq!(ready["about"]["pr"], 19);
    assert_eq!(ready["body"]["branch"], "topic");
    assert!(ready["body"].get("tested").is_none(), "{ready}");
    assert_eq!(ready["body"]["rule"], request["flow"]);
    let text = ready["body"]["text"].as_str().unwrap();
    for part in [
        "rule stack (revision 8)",
        "No test pass is stated.",
        "Checked the feature.",
    ] {
        assert!(text.contains(part), "{text}");
    }

    // A standalone wait opened before the stack rule applied still completes by its pass.
    let pass = crate::job::Item {
        seq: 1,
        delivery: 1,
        note: json!({"env":{"kind":"note.test"},"body":{
            "id":RUN,"build":BUILD,"head":head,"kind":"release","status":"pass",
            "platform":"macos","arch":"aarch64","host":"tester-a","steps":[]
        }}),
        matched: Some(json!({"kind":"build","purpose":"ready","result":{
            "build":{"host":"builder-a","platform":"macos","arch":"aarch64","status":"pass",
                "steps":[{"name":"compile","status":"pass"},
                    {"name":"docs","status":"skipped","selection":"unrelated"}]},
            "test":{"id":RUN,"host":"tester-a","platform":"macos","arch":"aarch64",
                "status":"pass","steps":[{"name":"unit","status":"pass"},
                    {"name":"gate","status":"skipped","left_for":"train",
                        "trigger_skip":"trigger-mismatch"},
                    {"name":"release","status":"skipped","reason":"",
                        "trigger_skip":"release-only"}]}
        }})),
    };
    let pass = Pass::of(&pass, &head).unwrap();
    let ready = note_send::stamp_ready(
        &job,
        &Cause::Pass(&pass),
        "topic",
        &head,
        Some("Release tests pending."),
        None,
    );
    assert_eq!(ready["body"]["rule"], request["flow"]);
    assert_eq!(ready["body"]["tested"], json!({"run":RUN,"build":BUILD}));
    let text = ready["body"]["text"].as_str().unwrap();
    assert!(text.contains(&format!("Release tests passed at this head ({head}).")));
    assert!(text.contains(&format!(
        "Build {BUILD} (pass) on macos/aarch64, host builder-a."
    )));
    assert!(text.contains(&format!(
        "Test run {RUN} (pass) on macos/aarch64, host tester-a."
    )));
    assert!(text.contains("- compile pass"));
    assert!(text.contains("- unit pass"));
    assert!(text.contains("- docs skipped (unrelated to the change)"));
    assert!(text.contains("- gate skipped (left to the landing group)"));
    assert!(text.contains("- release skipped (release-only)"));
    assert!(text.contains(
        "Release tests pending.\n\nThe bridge added this result after the author's text above."
    ));
    assert!(text.contains("completed the original standalone test wait"));
    assert!(text.contains("current turn carries rule stack (revision 8)"));
}

/// Why tree could not bring the branch to the pushed one, with the files in the way. It
/// left the checkout as it was, for a turn that recovers alone.
fn blocked_refresh(made: &Value, j: &Job) -> Result<Option<String>> {
    let Some(refresh) = made.get("refresh") else {
        return Ok(None);
    };
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let files = refresh["files"].as_array();
    let files = files.and_then(|all| all.iter().map(text).collect::<Option<Vec<_>>>());
    let (Some(why), Some(files), Some(_)) = (text(&refresh["blocked"]), files, j.recovers()) else {
        anyhow::bail!("tree make gave a `refresh` that is not for this request");
    };
    let mut told = single_line(&why, 512);
    if !files.is_empty() {
        let named = files.iter().take(work::MAX_NAMED);
        let named: Vec<_> = named.map(|f| single_line(f, 256)).collect();
        told.push_str(". Files in the way: ");
        told.push_str(&named.join(", "));
        if files.len() > named.len() {
            told.push_str(&format!(" and {} more", files.len() - named.len()));
        }
    }
    Ok(Some(told))
}

#[cfg(test)]
#[test]
fn a_blocked_refresh_is_told_with_its_files_to_a_turn_that_recovers() {
    let mut v = crate::job::example("recovery-lost-handoff");
    let made =
        crate::job::contract("tree/cmd.tree.make.v1.examples/ok/recover-refresh-blocked.json");
    let made = &made["result"];
    let j = Job::parse(&v).unwrap();
    let told = blocked_refresh(made, &j).unwrap().unwrap();
    assert_eq!(
        told,
        "branch q12-fix has diverged from origin/q12-fix. Files in the way: src/lib.rs"
    );
    let mut many = made.clone();
    many["refresh"] = json!({"blocked":"two\nlines","files":vec!["a\nb"; work::MAX_NAMED + 2]});
    let told = blocked_refresh(&many, &j).unwrap().unwrap();
    assert!(
        told.starts_with(r"two\nlines. Files in the way: a\nb, "),
        "{told}"
    );
    assert!(told.ends_with(" and 2 more"), "{told}");
    many["refresh"]["files"] = json!([]);
    assert_eq!(blocked_refresh(&many, &j).unwrap().unwrap(), r"two\nlines");
    for bad in [
        Value::Null,
        json!({"files":[]}),
        json!({"blocked":"","files":[]}),
        json!({"blocked":"why"}),
        json!({"blocked":"why","files":[1]}),
    ] {
        many["refresh"] = bad.clone();
        assert!(blocked_refresh(&many, &j).is_err(), "{bad}");
    }
    many.as_object_mut().unwrap().remove("refresh");
    assert_eq!(blocked_refresh(&many, &j).unwrap(), None);
    // Without `recover` tree has an error for it.
    v["owed"].as_object_mut().unwrap().remove("writer");
    assert!(blocked_refresh(made, &Job::parse(&v).unwrap()).is_err());
}

fn stamp(j: &Job) -> Stamp {
    Stamp {
        seat: j.serves(),
        family: j.binding.family.clone(),
        model: j.binding.model.clone(),
    }
}

/// A round end that committed nothing.
fn unpaid(start: &str, why: &str) -> (Value, bool) {
    let end = json!({"head":start,"commits":[],"branch":"task","pushed":false,
        "refusal":single_line(why, 512)});
    (end, false)
}

pub(crate) fn session(j: &Job) -> &'static str {
    if j.resume().is_some() {
        "resume"
    } else {
        "new"
    }
}

/// The result of a turn whose round end is owed. It is a crash only where no reason in
/// `unmade` is known.
fn unpaid_end(j: &Job, result: &mut Value, why: &str, unmade: Option<&Unmade>) {
    let outcome = match unmade {
        Some(Unmade::Refused(_)) => "blocked",
        Some(Unmade::Busy) => "busy",
        Some(Unmade::Blocked) => {
            return fail(j, result, &way::with(why, &way::renew(&j.key())), None);
        }
        Some(Unmade::Oversized) | Some(Unmade::BranchMismatch) | None => {
            return fail(j, result, why, None);
        }
    };
    result["outcome"] = outcome.into();
    result["why"] = json!(single_line(why, 512));
}

/// Whether `item` is the failure of a Ready build of `head`, or of its release tests.
fn failed_ready(item: &Item, head: &str) -> bool {
    item.note["body"]["status"] == "fail"
        && item
            .matched
            .as_ref()
            .is_some_and(|m| m["kind"] == "build" && m["purpose"] == "ready" && m["head"] == head)
}

fn with_merge_remarks(mut ready: Value, remarks: &[String]) -> Value {
    if !remarks.is_empty() {
        let text = ready["body"]["text"].as_str().unwrap_or_default();
        ready["body"]["text"] = json!(format!(
            "{text}\n\nMerge loss check\n{}",
            remarks.join("\n")
        ));
    }
    ready
}

pub(crate) fn fail(j: &Job, result: &mut Value, why: &str, ending: Option<Value>) {
    let why = single_line(why, 512);
    result["outcome"] = "failed".into();
    let ending = ending.unwrap_or_else(|| json!({"kind":"crashed","why":why}));
    result["failure"] = json!({"turn_id":j.turn_id,"why":why,"ending":ending});
    if !j.taskless() {
        result["failure"]["task"] = j.task();
    }
}

/// The bridge gave no rules, so the limits of a review are not known. It says nothing of the
/// work, so the Ready is kept and not refused (hgl-ai#7933).
#[derive(Debug, thiserror::Error)]
#[error("Cannot check review size for Ready: {0}")]
struct RulesUnread(String);

/// Why the Ready has to wait, where the rules were not read.
fn rules_unread<T>(limits: &Result<T>) -> Option<String> {
    let unread = limits.as_ref().err()?.downcast_ref::<RulesUnread>()?;
    Some(unread.to_string())
}

/// The turn ends clean, and `why` says that its Ready is kept and not sent.
fn ready_unsent(result: &mut Value, why: &str) {
    result["why"] = json!(single_line(why, 512));
}

/// The work is pushed at `head`, and its Ready was refused or could not be asked for. It
/// ends as a crash does, and `ready_refused` alone tells the two apart (hgl-ai#6699).
fn refuse_ready(j: &Job, result: &mut Value, head: &str, why: &str) {
    fail(j, result, why, None);
    // The contract's limit is in characters, so as many bytes always fit.
    result["failure"]["ready_refused"] = json!({"head":head,"reason":single_line(why, 4096)});
}

#[cfg(test)]
#[test]
fn a_reader_s_claim_lock_has_the_id_of_its_last_turn_alone() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::from([("XDG_STATE_HOME".into(), dir.path().as_os_str().into())]);
    let key = "host-a=demo=12=read-review";
    // A child that another thread starts has a copy of the descriptor until `exec`.
    let mut copies = Vec::new();
    for turn in ["20261219T100000Z-a-longer-turn", "20261219T110000Z-turn"] {
        let claim = claim_lock(&env, key).unwrap();
        copies.push(claim.file().try_clone().unwrap());
        let again = claim_lock(&env, key).err().unwrap();
        assert_eq!(again.to_string(), "in-use");
        // The author's turn, and another reader's.
        for other in ["host-a=demo=12", "host-a=demo=12=read-review-final"] {
            drop(claim_lock(&env, other).unwrap());
        }
        name_turn(claim.file(), turn).unwrap();
        let file = state_dir(&env).unwrap().join(format!("{key}.lock"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), turn);
    }
}

#[cfg(test)]
#[test]
fn a_refused_ready_has_its_reason_redacted_on_one_line_and_bounded() {
    let job = Job::parse(&crate::job::example("assign")).unwrap();
    let head = "a".repeat(40);
    let token = "synthetic".repeat(4);
    let tail = "é".repeat(4096);
    let why = format!("Ready refused:\n Bearer {token} {tail}");
    let mut result = json!({"outcome":"clean","messages":[]});
    refuse_ready(&job, &mut result, &head, &why);

    let refused = &result["failure"]["ready_refused"];
    assert_eq!(refused["head"], head);
    let reason = refused["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(r"Ready refused:\n [redacted] é"),
        "{reason}"
    );
    assert!(!reason.contains(&token) && !reason.contains('\n'));
    assert!(reason.len() > 4000 && reason.len() <= 4096);

    // The rest is as for any other failure.
    let failure = result["failure"].as_object_mut().unwrap();
    failure.remove("ready_refused");
    let mut plain = json!({"outcome":"clean","messages":[]});
    fail(&job, &mut plain, &why, None);
    assert_eq!(result, plain);
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    replies: crate::soft_limit::Replies,
    bridge: Option<Bridge>,
) -> Value {
    let mut control = Control::new(j, replies);
    control.bridge = bridge;
    control.stop = crate::child::Stop::new(env);
    let turn = execute(env, j, out, &mut control);
    let result = if j.role == "implementor" {
        crate::limits::live::scope(&j.binding.host, turn).await
    } else {
        turn.await
    };
    match result {
        Ok(v) => v,
        Err(e) if e.to_string() == "in-use" => {
            json!({"messages":[],"outcome":"busy","why":single_line(&format!("{e:#}"),512)})
        }
        Err(e) => {
            json!({"messages":[],"outcome":"prep-failed","why":single_line(&e.to_string(),512)})
        }
    }
}

async fn execute(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    if j.closes() {
        return crate::distil::turn(env, j, out, control).await;
    }
    if j.triage.is_some() {
        return crate::triage::turn(env, j, out, control).await;
    }
    if j.deputy() {
        return crate::deputy::turn(env, j, out, control).await;
    }
    if j.has_lines() {
        return crate::lines::turn(env, j, out, control).await;
    }
    if j.debugs() {
        return crate::debug::turn(env, j, out, control).await;
    }
    if j.test_writer() {
        return test_writer::turn(env, j, out, control).await;
    }
    if j.apart() {
        return crate::escalate::turn(env, j, out, control).await;
    }
    let mend = match &j.mend {
        Some(raw) => Some(crate::mend::Checked::validate(j, raw)?),
        None => None,
    };
    let claimed = if let Some(mend) = &mend {
        Some(mend.expected_branch.clone())
    } else if j.writes() && !j.test_writer() {
        let doc = crate::mend::read_claimed(j, control).await;
        if let Some((why, ending)) = control.ended() {
            let mut result = json!({"messages":[]});
            fail(j, &mut result, &why, Some(ending));
            return Ok(result);
        }
        doc.map(|d| d.branch)
    } else {
        None
    };
    let (key, locks) = (j.key(), j.locks());
    let claim = claim_lock(env, &locks)?;
    // A role can be killed while its run goes on. End that run before tree
    // refreshes the checkout or a round end commits what it is still writing. Only then may
    // `make` ask for the claim of the dead writer: tree does not look for its processes.
    let runs = RunLock::new(env, &locks)?;
    let idle = runs.settle().await?;
    let reads = j.review.is_some();
    if reads {
        name_turn(claim.file(), &j.turn_id)?;
    }
    let mut make = j.make();
    let user = make["user"].clone();
    let forced_branch = if let Some(branch) = claimed.as_deref()
        && make["create"]["kind"] == "implement"
    {
        make["create"]["branch"] = json!(branch);
        true
    } else {
        false
    };
    let stop = control.stop.clone();
    let mut made = control
        .step(launch::request(
            env,
            "hgl-ai",
            &["tree", "make"],
            &make,
            &stop,
        ))
        .await;
    let needs_retry = match &made {
        Err(e) => e.downcast_ref::<launch::Refusal>().is_some_and(|r| {
            r.code == "not-clean"
                && r.to_string()
                    .contains("requested branch differs from the working tree")
        }),
        Ok(v) => v["refresh"]["blocked"].as_str().is_some_and(|why| {
            why.starts_with("requested branch ") && why.ends_with(" is not the tree's own")
        }),
    };
    if forced_branch && control.ended().is_none() && needs_retry {
        make["create"].as_object_mut().unwrap().remove("branch");
        made = control
            .step(launch::request(
                env,
                "hgl-ai",
                &["tree", "make"],
                &make,
                &stop,
            ))
            .await;
    }
    let result = match made {
        // An ended make can have taken the tree: free it below.
        _ if control.ended().is_some() => {
            drop(idle);
            Err(anyhow::anyhow!("ended before the run"))
        }
        Err(e) if e.is::<launch::Interrupted>() => {
            drop(idle);
            Err(e)
        }
        Ok(made) => {
            run_held(
                env,
                j,
                &made,
                (mend, claimed, user),
                (&runs, idle),
                out,
                control,
            )
            .await
        }
        Err(e) => {
            let way = match e.downcast_ref::<launch::Refusal>().map(|r| r.code.as_str()) {
                Some("removed") => Some(way::removed(j)),
                Some("not-clean") => Some(way::renew(&j.key())),
                _ => None,
            };
            let why = match j.resume_head() {
                Some(head) if !e.is::<launch::InUse>() => {
                    format!("tree make for resume commit {head}: {e}")
                }
                _ if way.is_some() => e.to_string(),
                _ => return Err(e),
            };
            anyhow::bail!(match way {
                Some(way) => way::with(&why, &way),
                None => why,
            });
        }
    };
    let early = control.ended();
    // Even a rejected task file or a busy local lock owes this user a free.
    // Never trust a returned key to select a different tree for release.
    let free = json!({"key":key,"user":make["user"]});
    // The next user of the tree looks at other locks than a reader's. So a reader keeps the
    // tree while its run may go on, also where the turn failed for that already.
    let over = if reads {
        runs.settle().await.map(drop)
    } else {
        Ok(())
    };
    let released = match over {
        Ok(()) => control
            .step(launch::request(
                env,
                "hgl-ai",
                &["tree", "free"],
                &free,
                &stop,
            ))
            .await
            .and_then(|v| {
                ensure!(
                    v["key"] == key && v["freed"] == true,
                    "tree user was not held"
                );
                Ok(())
            }),
        Err(e) => Err(anyhow::anyhow!("the run of this turn may go on: {e:#}")),
    };
    let ended = control.ended();
    if let (Err(prep), Some((why, ending))) = (&result, &ended) {
        tracing::warn!(%prep, ?released, "ended before the run");
        let mut result = json!({"messages":[]});
        fail(j, &mut result, why, Some(ending.clone()));
        return Ok(result);
    }
    // An end that applied while tree freed the place.
    let late = ended.clone().filter(|_| early.is_none());
    let failed = match (released, late) {
        (_, Some((why, _))) => Some(why),
        (Err(e), None) => Some(format!(
            "tree free failed: {}",
            single_line(&e.to_string(), 200)
        )),
        (Ok(()), None) => None,
    };
    if let Some(release) = failed {
        let mut result = result.map_err(|prep| {
            anyhow::anyhow!(
                "{release}. Preparation failed: {}",
                single_line(&prep.to_string(), 200)
            )
        })?;
        fail(j, &mut result, &release, ended.map(|(_, ending)| ending));
        result["messages"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["kind"] == "evt.roles.run" || m["body"]["commit_refused"].is_object());
        // Keep durable commit/push facts. Without a build or Ready event,
        // no wait was added or retired. Omission preserves the prior model.
        if let Some(handoff) = result.get_mut("handoff") {
            handoff.as_object_mut().unwrap().remove("model");
            handoff["role"]["asked"] = json!(j.asked());
        }
        result["record"]["phase"] = json!("failed");
        result["record"]["outcome"] = json!("failed");
        result["record"]["error"] = result["failure"]["why"].clone();
        result["record"]["ending"] = result["failure"]["ending"].clone();
        return Ok(result);
    }
    result
}

async fn run_held(
    env: &Env,
    j: &Job,
    made: &Value,
    (mend, claimed, user): (Option<crate::mend::Checked>, Option<String>, Value),
    (runs, idle): (&RunLock, Idle),
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let mut ck = Checkout::lock_primary(made, j, claimed, user)?;
    ck.trees.git.under(control.stop.clone());
    if let Some(review) = &j.review {
        return review_turn(env, j, review, &ck, (runs, idle), out, control).await;
    }
    if let Some(mend) = mend {
        drop(idle);
        return mend_turn(env, j, &mend, &mut ck, control).await;
    }
    if let Some(head) = j.resume_head() {
        let actual = ck
            .trees
            .head()
            .map_err(|e| anyhow::anyhow!("cannot verify checkout for resume commit {head}: {e}"))?;
        ensure!(
            actual == head,
            "expected resume commit {head} at checkout HEAD, found {actual}"
        );
    }
    let mut draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});
    let refresh = blocked_refresh(made, j)?;
    let (prior, debtor) = ck.reconcile(j).map_err(|e| way::unread(e, &j.key()))?;
    let mut start = ck.trees.head()?;
    // A local writer id is not its bridge end envelope id. Leave the
    // durable journal alone until the bridge supplies the latter.
    ensure!(
        prior.active.is_none() || j.owed.is_some(),
        way::with(
            "unfinished writer needs the bridge's owed.turn end id",
            &way::renew(&j.key())
        )
    );
    // Nobody has settled a merge that a dead role left as Git made it, unless its run ended
    // well. One that it was committing is its round end's.
    ck.trees.drop_merge(&ck.dir).map_err(|e| match e {
        // The branch moved in that merge, and the files can be somebody's.
        TreeError::Invalid(why) => anyhow::anyhow!(way::with(&why, &way::renew(&j.key()))),
        e => e.into(),
    })?;
    // Refuse a wrong base before anything is committed or merged.
    if let Some(base) = j.conflict() {
        control.step(ck.trees.on_main(base)).await?;
        ensure!(control.ended().is_none(), "ended before the run");
    }
    // The work step reports a misplaced HEAD as a refusal. Let it do
    // so before deciding whether this turn can repair the earlier work.
    if j.owed.is_none()
        && let Some(reason) = ck
            .trees
            .off_branch(&ck.trees.checkout, ck.file.local().unwrap())?
    {
        anyhow::bail!(way::with(&reason, &way::renew(&j.key())));
    }
    let mut held = j
        .owed
        .as_ref()
        .and_then(|o| o.refusal.clone())
        .or(prior.held);
    let mut checkpoint = None;
    if let (Some(owed), Some(writer)) = (&j.owed, debtor) {
        let kept = prior.checkpoint.filter(|c| c.end == owed.turn);
        let before = writer.1.as_str();
        check_head(before)?;
        let kept = kept.map(|c| c.committed);
        ensure!(
            owed.committed.is_none() || kept.is_none() || owed.committed == kept,
            way::with(
                "the owed round end has another commit in the journal than at the bridge",
                &way::renew(&j.key())
            )
        );
        ck.journal(|rec| rec.recover(owed, &writer, stamp(j)))?;
        let (mut end, mut committed) = match owed.committed.as_ref().or(kept.as_ref()) {
            // Never commit over it: what the tree holds past it is the next writer's.
            Some(head) => (control.step(ck.push_end(env, j, before, head)).await, true),
            None => {
                control
                    .step(ck.round_end_for(env, j, before, Until::Push, &[]))
                    .await
            }
        };
        let mut unmade = ck.unmade.take();
        let ended = control.ended();
        let mut stop_after_owed =
            ended.is_some() || j.notes.is_none() || (end["pushed"] != true && j.pass().is_some());
        // Without a commit so far, the reason is of the commit and not of its push.
        let whole = committed;
        if matches!(unmade, Some(Unmade::Busy)) {
            stop_after_owed = true;
        }
        if !stop_after_owed && !committed {
            // Checkpoint the previous writer's admissible work before the
            // next writer touches it. Leave refused paths for the repair.
            let (mut snapshot, saved) = ck.round_end(before, Until::BeforeRepair).await;
            if !saved || snapshot.get("refusal").is_some() {
                // Without a durable checkpoint, beginning another writer
                // would replace the only record of who left these edits.
                stop_after_owed = true;
                committed = saved;
                unmade = ck.unmade.take();
            } else {
                snapshot["refusal"] = end["refusal"].take();
                committed = true;
            }
            end = snapshot;
        }
        end["turn"] = json!(owed.turn);
        start = end["head"].as_str().unwrap().into();
        if committed {
            end["committed"] = json!(start);
            ck.journal(|rec| {
                rec.checkpoint = Some(Checkpoint {
                    end: owed.turn.clone(),
                    writer: writer.0.clone(),
                    start: writer.1.clone(),
                    committed: start.clone(),
                });
            })?;
        }
        let mut refusal = end["refusal"].as_str().map(str::to_owned);
        if !stop_after_owed && !ck.at(&start)? {
            stop_after_owed = true;
            refusal.get_or_insert_with(|| format!("the checkout is not at {start}"));
        }
        if !stop_after_owed && control.bridge.is_some() {
            // The bridge checks whose round end this is.
            if work::is_writer(&writer.0, owed) {
                checkpoint = Some(ck.checkpoint(j, &writer.0, &end));
            } else {
                stop_after_owed = true;
                refusal.get_or_insert_with(|| {
                    "the journal does not name the turn that owes its round end".into()
                });
            }
        }
        result["owed_end"] = end.clone();
        if stop_after_owed {
            let why = end["refusal"].as_str();
            let told = match &unmade {
                // The turn that owes it has said the same refusal already.
                Some(Unmade::Refused(hits)) if owed.refusal.as_deref() != why => Some(hits),
                _ => None,
            };
            // Nothing is prepared here, so a bound turn may send no message: its failure has
            // the rule, the file and the line (hgl-ai#4260).
            let bound = control.bridge.is_some();
            if let Some(hits) = told.filter(|_| !bound) {
                result["messages"] = json!([hits.event(&j.turn_id)]);
            }
            if let Some((why, ending)) = ended {
                fail(j, &mut result, &why, Some(ending));
            } else if let Some(reason) = refusal {
                if matches!(unmade, Some(Unmade::Busy)) {
                    // It did nothing with its note, and it has no leave of the bridge to
                    // send a message. A failed turn's request comes again, and one without
                    // a note is told to the controller (hgl-ai#4258).
                    let left = if j.notes.is_some() {
                        "nothing was done with the note of this turn"
                    } else {
                        "the work is in the checkout and not committed"
                    };
                    fail(j, &mut result, &format!("{left}: {reason}"), None);
                } else if told.is_some() && bound {
                    fail(j, &mut result, &reason, None);
                } else if end["pushed"] == true {
                    // The journal or the checkout is of another turn's work, and the debt is
                    // paid all the same: a new place would change nothing.
                    fail(j, &mut result, &way::with(&reason, &way::paid(j)), None);
                } else {
                    unpaid_end(j, &mut result, &reason, unmade.as_ref());
                }
            }
            result["handoff"] = ck.handoff(j, &end, json!(j.asked()));
            draft.round_end(&end, committed);
            draft.finish(j, &mut result, &start, &ck.dir, None);
            return Ok(result);
        }
        if let Some(reason) = refusal {
            held = Some(if whole {
                reason
            } else {
                format!(
                    "{reason}\nRestore the task branch and resolve the refusal. Your repair starts at {start} and will be committed under your own stamp."
                )
            });
        }
    }

    if !j.pins.is_empty() {
        return pin_turn(
            env,
            j,
            &mut ck,
            (start, checkpoint),
            (result, draft),
            control,
        )
        .await;
    }
    // A pass that this turn brings takes the place of the kept one, and an override needs none.
    if j.pass().is_none() && j.ready.is_none() {
        ck.drop_replaced(&start, control).await;
    }
    let kept = ck.journal(|rec| {
        rec.pr = j.pr().or(rec.pr);
        crate::run_build::show(j, rec.build.as_ref(), &mut rec.shown);
        crate::run_build::hear(j, &mut rec.build);
        // A later Ready build of that head failed, so the pass is no longer its result.
        let failed = |pass: &mut Pass| j.items().iter().any(|i| failed_ready(i, &pass.head));
        rec.pass.take_if(failed);
        rec.clone()
    })?;
    let paid = result.get("owed_end").is_none_or(|e| e["pushed"] == true);
    if paid
        && let Some(ready) = control.step(ck.unsent(j, &start)).await
        && control.ended().is_none()
    {
        return unsent_turn(
            env,
            j,
            &mut ck,
            (start, checkpoint),
            ready,
            (result, draft),
            control,
        )
        .await;
    }
    let again = if paid && j.pass().is_none() && j.ready.is_none() {
        control.step(ck.unsent_pass(j, &start)).await
    } else {
        None
    };
    // This is a read-only turn. A stale pass must never publish edits it
    // discovered, or push a head to make its own precondition true.
    let over = j.ready.as_ref();
    let over = over.map(|o| Cause::Override(&o.request, kept.pr));
    if j.pass().is_some() || again.is_some() || over.is_some() {
        let pushed = match &j.ready {
            Some(o) => {
                let trees = &ck.trees;
                let check = trees.check_override(&ck.dir, &ck.file, &o.head, kept.pr);
                control.step(check).await
            }
            // `unsent_pass` has checked it.
            None if again.is_some() => Ok(()),
            None => {
                let check = ck.trees.check_ready(&ck.dir, &ck.file, &start);
                control.step(check).await
            }
        };
        let failed = match (control.ended(), pushed) {
            (Some((why, ending)), _) => Some((why, Some(ending))),
            (None, Err(why)) => Some((why, None)),
            (None, Ok(())) => None,
        };
        if let Some((why, ending)) = failed {
            fail(j, &mut result, &why, ending);
            // Preserve outstanding asks. Neither the checkout nor its
            // remote supplied evidence of a new writer or a new debt.
            if let Some(end) = result.get("owed_end") {
                draft.round_end(end, true);
                result["handoff"] = ck.handoff(j, end, json!(j.asked()));
            } else if let Some(h) = &j.handoff {
                result["handoff"] = json!({"role":h["record"]["role"]});
            }
            draft.finish(j, &mut result, &start, &ck.dir, None);
            return Ok(result);
        }
        let mut prepared =
            prepared::request((&j.turn_id, j.binding.number), false, Some(&start), "none");
        if let Some(checkpoint) = checkpoint {
            prepared["checkpoint"] = checkpoint;
        }
        let answer = control.prepare(&prepared).await;
        let refused = answer.denied();
        if refused.is_some() || control.ended().is_some() {
            let why = refused.unwrap_or_default();
            return Ok(ck.held_back(j, result, draft, &start, &why, control));
        }
        let end = json!({"head":start,"branch":"task","pushed":true,"commits":[]});
        draft.round_end(&end, true);
        let mended = if let Some(target) = ck.mend_target() {
            control
                .step(ck.mend_push(env, j, Some(&start), &target))
                .await
        } else {
            Ok(())
        };
        if let Err(why) = mended {
            if let Some((ewhy, ending)) = control.ended() {
                fail(j, &mut result, &ewhy, Some(ending));
            } else {
                refuse_ready(j, &mut result, &start, &why);
            }
            result["handoff"] = ck.handoff(j, &end, json!(j.waits()));
            result["round_end"] = end;
            draft.finish(j, &mut result, &start, &ck.dir, None);
            return Ok(result);
        }
        let waiting = ask::waiting(j, &Outbox::default(), &kept);
        let pass = match (j.pass(), again) {
            (Some(item), _) => match check_pass(j, &item.note, &start) {
                Ok(()) => ck.keep_pass(item, &start, control).await.map(Some),
                Err(e) => Err(e),
            },
            (None, Some(pass)) => Ok(Some(pass)),
            // The head of an override is checked, and an open question holds it as it does a
            // pass. The operator asked, so the turn says that no Ready went out.
            (None, None) if waiting.is_empty() => Ok(None),
            (None, None) => {
                let why = way::question(&waiting, j.repo(), j.issue());
                Err(anyhow::anyhow!(why))
            }
        };
        let (pass, fits) = match pass {
            Ok(pass) => (pass, Ok(())),
            Err(e) => (None, Err(e)),
        };
        let mut unsent = None;
        let review_size = if fits.is_err() || !waiting.is_empty() || ck.file.branch.is_none() {
            Ok(())
        } else if let Some(pass) = &pass {
            let waits = ck
                .pass_waits(env, j, (pass, j.pass().is_none()), None, control)
                .await;
            waits.map(|why| unsent = why)
        } else {
            let limits = ck.limits_now(env, j, false, control).await;
            crate::review::check_review_size(&ck.trees, &start, limits, control).await
        };
        match (control.ended(), fits, review_size, &ck.file.branch) {
            (Some((why, ending)), _, _, _) => {
                fail(j, &mut result, &why, Some(ending));
            }
            (None, Err(e), _, _) => fail(j, &mut result, &e.to_string(), None),
            (None, Ok(()), Err(e), _) => refuse_ready(j, &mut result, &start, &e.to_string()),
            // The answer starts a turn of the model, which can change the work or ask again.
            (None, Ok(()), Ok(()), _) if !waiting.is_empty() => {
                tracing::warn!("the pass makes no Ready. {}", ask::refusal(&waiting));
            }
            (None, Ok(()), Ok(()), _) if let Some(why) = &unsent => ready_unsent(&mut result, why),
            // The branch that `check_ready` read on the forge.
            (None, Ok(()), Ok(()), Some(branch)) => {
                let work = work::read_work(&ck.dir)?;
                let here = |kept: Option<(String, String)>| {
                    kept.filter(|(head, _)| *head == start)
                        .map(|(_, text)| text)
                };
                let (said, headline) = (here(work.ready), here(work.headline));
                let (said, headline) = (said.as_deref(), headline.as_deref());
                let checked = control
                    .step(ck.trees.check_merge_loss(
                        &start,
                        &ck.file.start,
                        said.unwrap_or_default(),
                    ))
                    .await;
                match (control.ended(), checked) {
                    (Some((why, ending)), _) => fail(j, &mut result, &why, Some(ending)),
                    (None, Err(why)) => fail(j, &mut result, &why.to_string(), None),
                    // An override's Ready takes the place of one that waits with a pass.
                    (None, Ok(_))
                        if pass.is_none()
                            && let Err(e) = ck.journal(WorkRecord::settle_pass) =>
                    {
                        refuse_ready(j, &mut result, &start, &e.to_string());
                    }
                    (None, Ok(remarks)) => {
                        let cause = pass.as_ref().map(Cause::Pass).or(over);
                        let cause = cause.expect("a pass or an override starts a Ready turn");
                        let ready =
                            note_send::stamp_ready(j, &cause, branch, &start, said, headline);
                        result["messages"] = json!([with_merge_remarks(ready, &remarks)]);
                    }
                }
            }
            (None, Ok(()), Ok(()), None) => fail(j, &mut result, "the task has no branch", None),
        }
        // Pass or fail, the reply ended its wait.
        result["handoff"] = ck.handoff(j, &end, json!(j.waits()));
        result["round_end"] = end;
        draft.finish(j, &mut result, &start, &ck.dir, None);
        return Ok(result);
    }
    // Only a read, so it waits for no leave, and an end meanwhile leaves no debt.
    let rules = base::read_rules(env, j, control).await;
    let limit = ck.review_limits(env, j, &rules, false, control).await;
    let base = base::load(env, j, rules, &[], control).await;
    let elsewhere = ck.elsewhere(j, control).await;
    if control.ended().is_some() {
        return Ok(ck.held_back(j, result, draft, &start, "", control));
    }
    let next = Successor {
        turn: j.turn_id.clone(),
        start: start.clone(),
        stamp: stamp(j),
    };
    let mut prepared = prepared::request(
        (&j.turn_id, j.binding.number),
        true,
        Some(&start),
        session(j),
    );
    if let Some(checkpoint) = checkpoint {
        prepared["checkpoint"] = checkpoint;
    }
    if let Some(why) = ck.prepare_writer(j, &prepared, &next, control).await? {
        return Ok(ck.held_back(j, result, draft, &start, &why, control));
    }
    let handler = TurnHandler {
        env,
        job: j,
        trees: &ck.trees,
        dir: &ck.dir,
        start: Some(&ck.file.start),
        scope: None,
        kept: &kept,
        tests: None,
        debug: None,
        out: Default::default(),
    };
    let unsent = kept.unsent.as_ref().map(|u| &u.said.headline);
    let untold = unsent.or(kept.untold.as_ref());
    let mut run = Run::default();
    let mut shown_given = None;
    let limits = Limits::read(env);
    // From here every way out is through the round end.
    if control.ended().is_none() {
        let launched = async {
            let merge = control.step(ck.merge(env, j)).await?;
            ensure!(control.ended().is_none(), "ended before the run");
            let main = work::read_work(&ck.dir)?.main;
            let ready = Ask::of(&ck.trees, main.as_deref())?;
            let session = launch::session(env, &handler, &ck.dir, control, &mut run).await?;
            ck.programs(env, j, &limits, session.dir());
            let prompt_limit = crate::review::prompt_limit(env, &j.binding.runtime)?;
            let fitted = prompt::build_fitted(
                prompt::Context {
                    job: j,
                    file: &ck.meta,
                    held: held.as_deref(),
                    refresh: refresh.as_deref(),
                    formatted: kept.formatted.as_deref(),
                    format_errors: kept.format_errors(&start),
                    unsent: untold.map(String::as_str),
                    passed: kept.passed(&start),
                    pass: kept.pass(&start).as_ref(),
                    elsewhere: &elsewhere,
                    build: kept.build.as_ref(),
                    merge: merge.as_ref(),
                    ready: &ready,
                    given: j.resume().and_then(|_| kept.given.get(&j.session_name())),
                    limits: &limits,
                    relay: control.bridge.is_some(),
                },
                &prompt::start(&base),
                &ck.dir,
                prompt_limit,
            )?;
            shown_given = Some(fitted.given);
            record::reset_audit(&ck.dir);
            ck.forget_given(j)?;
            let prompt = fitted.prompt;
            launch::run_with(
                env, &handler, &ck.dir, session, prompt, idle, out, control, &mut run,
            )
            .await
        };
        if let Err(e) = launched.await {
            run.failed(e);
        }
    } else {
        // No run takes the lock that the round end waits for.
        drop(idle);
    }
    if run.prompt_delivered
        && kept.formatted.is_some()
        && let Err(e) = ck.journal(|rec| {
            if rec.formatted == kept.formatted {
                rec.formatted = None;
            }
        })
    {
        tracing::warn!("the next turn shows the formatter notice again: {e}");
    }
    if run.prompt_delivered
        && untold.is_some()
        && let Err(e) = ck.journal(|rec| rec.untold = None)
    {
        tracing::warn!("the next turn is told of the unsent Ready again: {e}");
    }
    // No early return from launch can bypass the writer's round end. It
    // commits only once every process of the run is gone (PROTO-28 step 3).
    let mut events = handler.out.into_inner();
    let asked = events.ready.as_ref().map(|r| r.0.clone());
    let (end, committed) = match runs.settle().await {
        Ok(_idle) => {
            // Without a model that looked at it, a conflict without markers is not settled.
            let well = run.error.is_none() && !run.quota && control.ended().is_none();
            let settled = if well {
                ck.accept_merge()
            } else {
                ck.trees.drop_merge(&ck.dir).map_err(Into::into)
            };
            match (settled, asked.filter(|_| well)) {
                // Without a build to come, a head that moved again serves nobody.
                (Ok(()), Some(choice)) => {
                    // The run can have been replaced while the model worked.
                    ck.drop_replaced(&start, control).await;
                    control.step(ck.ready_end(env, j, &start, &choice)).await
                }
                (Ok(()), None) => {
                    control
                        .step(ck.round_end_for(env, j, &start, Until::Push, &[]))
                        .await
                }
                (Err(e), _) => unpaid(&start, &format!("no commit: {e}")),
            }
        }
        Err(e) => unpaid(
            &start,
            &format!("no commit: this turn's run may go on: {e:#}"),
        ),
    };
    draft.round_end(&end, committed);
    let unmade = ck.unmade.take();
    let head = end["head"].as_str().unwrap();
    // A rewind or a failed rev-list can leave an empty commit list despite
    // a changed head. Only a completed round at the same head needs launch evidence.
    let can_write = end["pushed"] != true || head != start || run.can_write();
    if end["pushed"] == true
        && let Some(previous) = result.get_mut("owed_end").and_then(Value::as_object_mut)
        && previous["pushed"] != true
        && let Some(paid) = previous["head"].as_str()
        && matches!(ck.trees.holds(&ck.trees.checkout, head, paid), Ok(true))
    {
        previous.insert("pushed".into(), true.into());
        previous.remove("refusal");
    }
    ck.keep_given(j, &run, control, shown_given.as_ref());
    base.state(env, j, &mut result, &run);
    if let Err(e) = ck.journal(|rec| ask::keep(j, &events, rec)) {
        tracing::warn!("a question for another issue will hold this task's Ready: {e}");
    }
    // Another git held up the commit. The round end that pays it later can send nothing, so
    // only a worker that said something else, and asked for no Ready, is not left standing.
    let stands = matches!(unmade, Some(Unmade::Busy))
        && (events.ready.is_some() || events.build.is_some() || events.messages.is_empty());
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        events.messages.push(record::usage(j, &run));
    }
    if let Some(Unmade::Refused(hits)) = &unmade {
        events.messages.push(hits.event(&j.turn_id));
    }
    let mut unsent = None;
    // Ready needs a round end that is paid and a run without a fault.
    let ready = match events.ready {
        Some(_) if run.error.is_some() || run.quota || control.ended().is_some() => None,
        Some((build, said)) if stands => {
            let kept = ck.journal(|rec| {
                let order = rec.order.clone();
                rec.unsent = order.map(|order| Unsent { order, build, said });
            });
            if let Err(e) = kept {
                tracing::warn!("the Ready is not kept, and the model has to ask again: {e}");
            }
            None
        }
        Some((choice, said)) if end["refusal"].is_null() => {
            let check = ck.check_ready(j, head, &choice, &said.text);
            match control.step(check).await {
                Ok(ready) => {
                    let at = (head, &ready);
                    let waits = ck.ready_waits(env, j, at, &said, Some(limit), control);
                    match waits.await {
                        Ok(None) => Some(ck.send_ready(j, head, ready, said)),
                        Ok(Some(why)) => {
                            let kept = match ready {
                                // The journal has it with the pass.
                                ReadyAtHead::Passed(..) => Ok(()),
                                _ => ck.keep_unsent(j, choice, said),
                            };
                            match kept {
                                Ok(()) => {
                                    unsent = Some(why);
                                    None
                                }
                                Err(e) => Some(Err(not_kept(&why, &e))),
                            }
                        }
                        Err(e) => Some(Err(e)),
                    }
                    .map(|sent| sent.map_err(|e| e.to_string()))
                }
                Err(why) => Some(Err(why)),
            }
        }
        _ => None,
    };
    // As a Ready does, and it is none: no Ready follows from its result.
    let well = run.error.is_none() && !run.quota && control.ended().is_none();
    let trial = events
        .build
        .filter(|_| well && end["refusal"].is_null())
        .map(|wanted| ck.trial(j, head, &wanted));
    if let Some((why, ending)) = control.ended() {
        fail(j, &mut result, &why, Some(ending));
    } else if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = "quota".into();
        result["why"] = json!("allowance spent");
    } else if let Some(why) = end["refusal"].as_str() {
        if stands {
            fail(j, &mut result, why, None);
        } else {
            unpaid_end(j, &mut result, why, unmade.as_ref());
        }
    } else {
        match ready {
            Some(Err(why)) => refuse_ready(j, &mut result, head, &why),
            Some(Ok(message)) => events.messages.push(message),
            None => {
                if let Some(why) = &unsent {
                    ready_unsent(&mut result, why);
                }
            }
        }
        match trial.transpose() {
            Err(why) => {
                let why = format!("the work is pushed, and no build was asked for: {why}");
                fail(j, &mut result, &why, None);
            }
            Ok(message) => events.messages.extend(message.flatten()),
        }
    }
    let mut handoff = ck.handoff(j, &end, json!(j.waits()));
    if result["outcome"] == "clean"
        && let Some(model) = run
            .capture
            .as_ref()
            .and_then(|c| c.model(&j.turn_id))
            .or_else(|| record::model(&j.turn_id, &run.result))
    {
        handoff["model"] = model;
    }
    result["round_end"] = end;
    result["handoff"] = handoff;
    result["messages"] = json!(events.messages);
    draft.finish(j, &mut result, &start, &ck.dir, can_write.then_some(&run));
    Ok(result)
}

/// Mend a wrong-branch Ready refusal without running a model (`cmd.roles.turn.v5`, hgl-ai#8803).
async fn mend_turn(
    env: &Env,
    j: &Job,
    mend: &crate::mend::Checked,
    ck: &mut Checkout,
    control: &mut Control<'_>,
) -> Result<Value> {
    let mut draft = record::Draft::new(j);
    draft.mend(&mend.refusal_id);
    let mut result = json!({"outcome":"clean","messages":[]});
    let prior = work::read_work(&ck.dir).map_err(|e| way::unread(e.into(), &j.key()))?;
    ensure!(
        prior.active.is_none(),
        way::with(
            "unfinished writer needs the bridge's owed.turn end id",
            &way::renew(&j.key())
        )
    );
    let start = ck.trees.head()?;
    let prepared = prepared::request((&j.turn_id, j.binding.number), false, Some(&start), "none");
    let refused = control.prepare(&prepared).await.denied();
    if refused.is_some() || control.ended().is_some() {
        let why = refused.unwrap_or_default();
        return Ok(ck.held_back(j, result, draft, &start, &why, control));
    }
    let outcome = control
        .step(ck.trees.mend_git(
            &ck.dir,
            &ck.file,
            Some(&mend.ready_head),
            &mend.expected_branch,
        ))
        .await;
    let end = match (control.ended(), outcome) {
        (Some((why, ending)), _) => {
            fail(j, &mut result, &why, Some(ending));
            json!({"head":start,"branch":"task","pushed":false,"commits":[],"refusal":single_line(&why, 512)})
        }
        (None, Ok(crate::mend::Outcome::Mended)) => {
            match control
                .step(ck.register_branch(env, j, &mend.expected_branch, &mend.ready_head))
                .await
            {
                Ok(()) if control.ended().is_none() => {
                    result["messages"] = json!([mend.ready_message()]);
                    json!({"head":mend.ready_head,"branch":"task","pushed":true,"commits":[]})
                }
                Ok(()) => {
                    let (why, ending) = control.ended().unwrap();
                    fail(j, &mut result, &why, Some(ending));
                    json!({"head":mend.ready_head,"branch":"task","pushed":true,"commits":[],"refusal":single_line(&why, 512)})
                }
                Err(e) => {
                    let why = e.to_string();
                    if let Some((ewhy, ending)) = control.ended() {
                        fail(j, &mut result, &ewhy, Some(ending));
                    } else {
                        refuse_ready(j, &mut result, &mend.ready_head, &why);
                    }
                    json!({"head":mend.ready_head,"branch":"task","pushed":true,"commits":[],"refusal":single_line(&why, 512)})
                }
            }
        }
        (
            None,
            Ok(crate::mend::Outcome::NotContaining {
                head,
                remote_head,
                branch,
            }),
        ) => {
            let why = crate::mend::Outcome::not_containing_reason(&head, &branch, &remote_head);
            refuse_ready(j, &mut result, &head, &why);
            json!({"head":head,"branch":"task","pushed":true,"commits":[]})
        }
        (None, Ok(crate::mend::Outcome::WrongHead { actual, expected })) => {
            let why = format!(
                "checkout HEAD {actual} differs from Ready head {expected}; nothing was switched or pushed"
            );
            refuse_ready(j, &mut result, &actual, &why);
            json!({"head":actual,"branch":"task","pushed":false,"commits":[],"refusal":single_line(&why, 512)})
        }
        (None, Ok(crate::mend::Outcome::Dirty(why) | crate::mend::Outcome::PushFailed(why))) => {
            refuse_ready(j, &mut result, &start, &why);
            json!({"head":start,"branch":"task","pushed":false,"commits":[],"refusal":single_line(&why, 512)})
        }
        (None, Ok(crate::mend::Outcome::SwitchFailed(why))) => {
            refuse_ready(j, &mut result, &mend.ready_head, &why);
            json!({"head":mend.ready_head,"branch":"task","pushed":true,"commits":[],"refusal":single_line(&why, 512)})
        }
        (None, Err(e)) => {
            let why = e.to_string();
            refuse_ready(j, &mut result, &start, &why);
            json!({"head":start,"branch":"task","pushed":false,"commits":[],"refusal":single_line(&why, 512)})
        }
    };
    draft.mend_end(&end);
    let mut handoff = ck.handoff(j, &end, json!(j.asked()));
    if end["pushed"] != true {
        handoff["role"].as_object_mut().unwrap().remove("owed");
        handoff["role"]["head"] = end["head"].clone();
    }
    result["handoff"] = handoff;
    result["round_end"] = end;
    draft.finish(j, &mut result, &start, &ck.dir, None);
    Ok(result)
}

/// The turn that brings again the order of a turn whose Ready could not go out (hgl-ai#4258).
/// The work is on the forge by now, so it can send the message with no model. `at` is the
/// start, with the checkpoint of an owed round end.
async fn unsent_turn(
    env: &Env,
    j: &Job,
    ck: &mut Checkout,
    (start, checkpoint): (String, Option<Value>),
    (unsent, ready): (Unsent, ReadyAtHead),
    (mut result, mut draft): (Value, record::Draft),
    control: &mut Control<'_>,
) -> Result<Value> {
    let mut prepared =
        prepared::request((&j.turn_id, j.binding.number), false, Some(&start), "none");
    if let Some(checkpoint) = checkpoint {
        prepared["checkpoint"] = checkpoint;
    }
    // Until this turn may act, has the rules and was not ended, the journal keeps the Ready. It
    // is dropped before its build is asked for, so one that is stated as refused below is never
    // sent by a later turn. Where it cannot be dropped nothing is asked for, and the same order
    // can send it later.
    let dropped = match work::WithoutUnsent::stage(&ck.dir) {
        Ok(dropped) => dropped,
        Err(e) => return Ok(ck.held_back(j, result, draft, &start, &e.to_string(), control)),
    };
    let refused = control.prepare(&prepared).await.denied();
    if refused.is_some() || control.ended().is_some() {
        let why = refused.unwrap_or_default();
        return Ok(ck.held_back(j, result, draft, &start, &why, control));
    }
    let mended = if let Some(target) = ck.mend_target() {
        control
            .step(ck.mend_push(env, j, Some(&start), &target))
            .await
    } else {
        Ok(())
    };
    if let Err(why) = mended {
        control.heard().await;
        if control.ended().is_none()
            && let Err(e) = dropped.commit()
        {
            return Ok(ck.held_back(j, result, draft, &start, &e.to_string(), control));
        }
        let end = json!({"head":start,"branch":"task","pushed":true,"commits":[]});
        draft.round_end(&end, true);
        if let Some((ewhy, ending)) = control.ended() {
            fail(j, &mut result, &ewhy, Some(ending));
        } else {
            refuse_ready(j, &mut result, &start, &why);
        }
        result["handoff"] = ck.handoff(j, &end, json!(j.waits()));
        result["round_end"] = end;
        draft.finish(j, &mut result, &start, &ck.dir, None);
        return Ok(result);
    }
    let (at, said) = ((start.as_str(), &ready), unsent.said);
    let waits = ck.ready_waits(env, j, at, &said, None, control).await;
    control.heard().await;
    // One that waits for its build stays as it is. The journal has any other with its pass.
    let stays = matches!(waits, Ok(Some(_))) && !matches!(ready, ReadyAtHead::Passed(..));
    if !stays
        && control.ended().is_none()
        && let Err(e) = dropped.commit()
    {
        return Ok(ck.held_back(j, result, draft, &start, &e.to_string(), control));
    }
    let end = json!({"head":start,"branch":"task","pushed":true,"commits":[]});
    draft.round_end(&end, true);
    if let Some((why, ending)) = control.ended() {
        fail(j, &mut result, &why, Some(ending));
    } else {
        let sent = match waits {
            Ok(None) => ck.send_ready(j, &start, ready, said).map(Ok),
            Ok(Some(why)) => Ok(Err(why)),
            Err(e) => Err(e),
        };
        match sent {
            Ok(Ok(message)) => result["messages"] = json!([message]),
            Ok(Err(why)) => ready_unsent(&mut result, &why),
            Err(e) => refuse_ready(j, &mut result, &start, &e.to_string()),
        }
    }
    result["handoff"] = ck.handoff(j, &end, json!(j.waits()));
    result["round_end"] = end;
    draft.finish(j, &mut result, &start, &ck.dir, None);
    Ok(result)
}

/// The pin updater's turn (hgl-ai#3100): one commit that sets the pins, one push, and the
/// Ready at that head. No model runs. `at` is the start, with the checkpoint of an owed
/// round end.
async fn pin_turn(
    env: &Env,
    j: &Job,
    ck: &mut Checkout,
    (start, checkpoint): (String, Option<Value>),
    (mut result, mut draft): (Value, record::Draft),
    control: &mut Control<'_>,
) -> Result<Value> {
    // Only read so far: a refusal leaves the tree as it is, and owes nothing.
    let pins = match ck.trees.pins_to_set(&j.pins) {
        Ok(pins) => pins,
        Err(e) => {
            fail(j, &mut result, &format!("no pin was set: {e}"), None);
            if let Some(end) = result.get("owed_end") {
                draft.round_end(end, true);
                result["handoff"] = ck.handoff(j, end, json!(j.asked()));
            } else if let Some(h) = &j.handoff {
                result["handoff"] = json!({"role":h["record"]["role"]});
            }
            draft.finish(j, &mut result, &start, &ck.dir, None);
            return Ok(result);
        }
    };
    let next = Successor {
        turn: j.turn_id.clone(),
        start: start.clone(),
        stamp: stamp(j),
    };
    let mut prepared =
        prepared::request((&j.turn_id, j.binding.number), true, Some(&start), "none");
    if let Some(checkpoint) = checkpoint {
        prepared["checkpoint"] = checkpoint;
    }
    if let Some(why) = ck.prepare_writer(j, &prepared, &next, control).await? {
        return Ok(ck.held_back(j, result, draft, &start, &why, control));
    }
    let pins = if control.ended().is_none() {
        pins
    } else {
        vec![]
    };
    let (end, committed) = control
        .step(ck.round_end_for(env, j, &start, Until::Push, &pins))
        .await;
    draft.round_end(&end, committed);
    if end["pushed"] != true || end["head"] != start.as_str() {
        draft.wrote(&start);
    }
    let ready = match end["head"].as_str() {
        Some(head) if end["pushed"] == true && control.ended().is_none() => {
            control.step(ck.pin_ready(j, head)).await
        }
        _ => Ok(None),
    };
    if let Some((why, ending)) = control.ended() {
        fail(j, &mut result, &why, Some(ending));
    } else if let Some(why) = end["refusal"].as_str() {
        match ck.unmade.take() {
            // The round end that pays this one has no note, so it sets no pin. A failed
            // turn's request comes again (hgl-ai#4661).
            Some(Unmade::Busy) => {
                let why = format!("the pins are not committed and pushed: {why}");
                fail(j, &mut result, &why, None);
            }
            unmade => unpaid_end(j, &mut result, why, unmade.as_ref()),
        }
    } else {
        match ready {
            Ok(Some(ready)) => result["messages"] = json!([ready]),
            Ok(None) => {}
            Err(why) if why.is::<crate::merge_loss::Loss>() => {
                // A pin turn has no author. Park the request and give the controller
                // the information needed to hand the pushed head to an implementor.
                let mut about = j.task();
                about["head"] = end["head"].clone();
                let text = format!(
                    "[{}] Pins pushed at {} on {} and Ready blocked. Assign an implementor to inspect the merge and submit Ready with an explanation if the deletion is intended. {}",
                    j.role,
                    end["head"].as_str().unwrap_or_default(),
                    ck.file.branch.as_deref().unwrap_or_default(),
                    single_line(&why.to_string(), 1024)
                );
                result["outcome"] = "blocked".into();
                result["why"] = json!(single_line(&why.to_string(), 512));
                result["messages"] = json!([{
                    "kind": "evt.roles.blocked", "about": about, "body": {"text": text}
                }]);
            }
            // The request of a failed turn comes again, and its replay sends the Ready.
            Err(why) => {
                let why = format!("the pins are pushed, and no Ready was sent: {why}");
                fail(j, &mut result, &why, None);
            }
        }
    }
    result["handoff"] = ck.handoff(j, &end, json!(j.waits()));
    result["round_end"] = end;
    draft.finish(j, &mut result, &start, &ck.dir, None);
    Ok(result)
}

async fn review_turn(
    env: &Env,
    j: &Job,
    review: &crate::review::Review,
    ck: &Checkout,
    (runs, idle): (&RunLock, Idle),
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let prior = work::read_work(&ck.dir).map_err(|e| way::unread(e.into(), &j.key()))?;
    ensure!(
        prior.active.is_none()
            && prior.held.is_none()
            && prior.pending.is_none()
            && prior.committing.is_none(),
        "unfinished task writer"
    );
    let scope = control
        .step(crate::review::Scope::checkout(
            &ck.trees, &ck.file, &ck.meta, review,
        ))
        .await?;
    ensure!(control.ended().is_none(), "ended before the run");
    let base = base::start(env, j, control).await;
    ensure!(control.ended().is_none(), "ended before the run");
    let draft = record::Draft::new(j);
    let handler = TurnHandler {
        env,
        job: j,
        trees: &ck.trees,
        dir: &ck.dir,
        start: None,
        scope: Some(&scope),
        kept: &prior,
        tests: None,
        debug: None,
        out: Default::default(),
    };
    let limits = Limits::read(env);
    let relay = control.bridge.is_some();
    let limit = crate::review::prompt_limit(env, &j.binding.runtime)?;
    let diff = scope.render_diff(&ck.trees, review, limit)?;
    let base_text = prompt::start(&base);
    let given = j.resume().and_then(|_| prior.given.get(&j.session_name()));
    let mut fitted = prompt::review_fitted(
        j, review, &scope, given, &limits, relay, &base_text, &diff, &ck.dir, limit,
    )?;
    let prepared = prepared::request(
        (&j.turn_id, j.binding.number),
        false,
        Some(&review.head),
        session(j),
    );
    let refused = control.prepare(&prepared).await.denied();
    if refused.is_some() || control.ended().is_some() {
        let (result, why) = (json!({"messages":[]}), refused.unwrap_or_default());
        return Ok(ck.held_back(j, result, draft, &review.head, &why, control));
    }
    ck.forget_given(j)?;
    let mut run = Run::default();
    let launched = async {
        let session = launch::session(env, &handler, &ck.dir, control, &mut run).await?;
        if review.kind == Kind::Review && j.programs.as_ref().is_some_and(|rows| !rows.is_empty()) {
            ck.programs(env, j, &limits, session.dir());
            fitted = prompt::review_fitted(
                j, review, &scope, given, &limits, relay, &base_text, &diff, &ck.dir, limit,
            )?;
        }
        let prompt = std::mem::take(&mut fitted.prompt);
        launch::run_with(
            env, &handler, &ck.dir, session, prompt, idle, out, control, &mut run,
        )
        .await
    };
    if let Err(e) = launched.await {
        run.failed(e);
    }
    // What is left of the run can still write, so the checkout is looked at after its end.
    let over = runs.settle().await;
    ck.keep_given(j, &run, control, Some(&fitted.given));
    let mut result = json!({"outcome":"clean","messages":[]});
    base.state(env, j, &mut result, &run);
    let mut messages = handler.out.into_inner().messages;
    // An accepted draft is provisional until cap and the adaptor finish
    // successfully and the checkout is still the one reviewed.
    if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = json!("quota");
        result["why"] = json!("allowance spent");
    } else if let Err(e) = &over {
        let why = format!("the run of this turn may go on: {e:#}");
        fail(j, &mut result, &why, None);
    } else if let Err(e) = scope.check(&ck.trees, review) {
        fail(j, &mut result, &e.to_string(), None);
    } else if messages.iter().all(ask::is_words) {
        let why = match review.kind {
            Kind::Review => "missing review receipt",
            Kind::Signoff => "missing sign-off",
            Kind::Read => "missing answer to the contract read",
        };
        fail(j, &mut result, &way::with(why, &way::unanswered(j)), None);
    }
    if result["outcome"] != "clean" {
        // What a control seat said to the owner is no answer to the request, and stands.
        messages.retain(ask::is_words);
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        messages.push(record::usage(j, &run));
    }
    result["messages"] = json!(messages);
    draft.finish(
        j,
        &mut result,
        &review.head,
        &ck.dir,
        run.launched.then_some(&run),
    );
    Ok(result)
}
