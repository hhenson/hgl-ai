//! The round end of a worker that has a copy of the task's tree: a test writer (hgl-ai#5372)
//! or a debugger (hgl-ai#5394). Its commits go to a probe branch, and none reaches the
//! task's own.
use super::*;

/// `git` with no hook of the repository.
const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// The checkout of the copy at `dir`, as the round end takes it: on the probe branch.
pub(super) fn checkout(
    j: &Job,
    branch: &str,
    dir: PathBuf,
    start: &str,
    control: &Control<'_>,
) -> Result<Checkout> {
    let meta = json!({"repo":j.repo(),"issue":j.issue(),"start":start,"branch":branch});
    let file = serde_json::from_value(meta.clone())?;
    let mut ck = Checkout::open(dir, file, meta, true)?;
    ck.trees.git.under(control.stop.clone());
    Ok(ck)
}

impl Checkout {
    pub(super) fn quiet_git(&self, args: &[&str]) -> Result<()> {
        let args = NO_HOOKS.iter().chain(args);
        self.trees.git.run(&self.trees.checkout, args)?;
        Ok(())
    }

    /// The round end of the copy: its commit, on the forge at the probe branch.
    pub(super) async fn probe_end(&self, start: &str, until: Until) -> (Value, bool) {
        let (mut end, committed) = self.round_end(start, until).await;
        end["branch"] = json!("probe");
        (end, committed)
    }

    /// The round end that keeps no file back. What the commit refuses goes: `tree copy` moves
    /// only a clean tree. Gives also why files were dropped, where some were.
    pub(super) async fn settle(&self, start: &str) -> (Value, bool, Option<String>) {
        let (end, committed) = self.probe_end(start, Until::Push).await;
        if !matches!(
            *self.unmade.borrow(),
            Some(Unmade::Refused(_) | Unmade::Oversized)
        ) {
            return (end, committed, None);
        }
        let (kept, saved) = self.probe_end(start, Until::BeforeRepair).await;
        if !saved || kept.get("refusal").is_some() {
            return (end, committed, None);
        }
        let dropped = self
            .quiet_git(&["reset", "--quiet", "--hard", "HEAD"])
            .and_then(|()| self.quiet_git(&["clean", "-ffdq"]));
        if let Err(e) = dropped {
            tracing::warn!("the refused files of a probe stay: {e}");
            return (end, committed, None);
        }
        tracing::warn!("files of a probe are dropped: {}", end["refusal"]);
        let why = end["refusal"].as_str().unwrap_or_default().to_owned();
        let (end, committed) = self.probe_end(start, Until::Push).await;
        (end, committed, Some(why))
    }

    /// Leave the probe branch, once the forge has it. The clone that the trees share keeps no
    /// branch for each ask.
    pub(super) fn leave(&self, branch: &str) {
        let left = self
            .quiet_git(&["switch", "--quiet", "--detach"])
            .and_then(|()| self.quiet_git(&["branch", "--quiet", "-D", branch]));
        if let Err(e) = left {
            tracing::warn!("the probe branch stays in the clone: {e}");
        }
    }

    /// Whether a run that started at `start` left no edit and no commit.
    fn untouched(&self, start: &str) -> Result<bool> {
        let src = &self.trees.checkout;
        // The files of a submodule are in no commit of the tree.
        let args = ["status", "--porcelain", "--ignore-submodules=dirty"];
        Ok(self.trees.head()? == start && self.trees.git.run(src, args)?.is_empty())
    }
}

/// The round end of a debugger's run.
pub(crate) struct Paid {
    ck: Checkout,
    branch: String,
    pub end: Value,
    pub committed: bool,
    /// Why files of the run are in no commit, and gone.
    pub dropped: Option<String>,
}

impl Paid {
    /// Leave the branch. The caller has kept the head by then: without it, the next commit
    /// would not stand on what the forge has.
    pub fn leave(&self) {
        self.ck.leave(&self.branch);
    }
}

/// Put the copy at `dir` on `branch`, for a run that starts at `start`.
pub(crate) fn begin(
    j: &Job,
    branch: &str,
    dir: PathBuf,
    start: &str,
    control: &Control<'_>,
) -> Result<()> {
    let ck = checkout(j, branch, dir, start, control)?;
    ck.trees.work_begin(&ck.dir, stamp(j))?;
    ck.quiet_git(&["switch", "--quiet", "--no-guess", "-C", branch])
}

/// Go back to `branch`, which a dead turn was on. An error where the clone has none.
pub(crate) fn again(
    j: &Job,
    branch: &str,
    dir: PathBuf,
    start: &str,
    control: &Control<'_>,
) -> Result<()> {
    let ck = checkout(j, branch, dir, start, control)?;
    ck.quiet_git(&["switch", "--quiet", "--no-guess", branch])
}

/// Commit what a run left at `dir` and push it to `branch`. None: it left nothing, and no
/// `build` needs the branch, so the forge is not asked.
pub(crate) async fn pay(
    j: &Job,
    branch: &str,
    dir: PathBuf,
    start: &str,
    build: bool,
    control: &mut Control<'_>,
) -> Result<Option<Paid>> {
    let ck = checkout(j, branch, dir, start, control)?;
    if !build && ck.untouched(start)? {
        ck.leave(branch);
        return Ok(None);
    }
    let (end, committed, dropped) = control.step(ck.settle(start)).await;
    Ok(Some(Paid {
        ck,
        branch: branch.to_owned(),
        end,
        committed,
        dropped,
    }))
}
