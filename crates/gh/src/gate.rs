//! The merge gate, `gh merge-if-clean REPO PR HEAD`, ported from the shell gate with every
//! check it made. A pull request is merged only when all hold:
//!
//! - its head is the `HEAD` asked for, or the merge of that head with the present `main`
//!   that bringing it up to date made;
//! - it targets `main`, is open, is not a draft, and has no conflict or blocking review thread;
//! - for hgl-ai, the tier label meets the minimum at the head being landed;
//! - unless exempt, it has the required independent review.
//!   The PR ledger must name its task;
//!   families come from PR and task ledgers plus live trees of those tasks, `closes`, or the
//!   PR's current branch. It can keep its parent's receipt if updating from main only brings
//!   in unrelated paths. For hgl-ai, Git verifies receipt carry through merges from main,
//!   including documentation-only conflict resolutions. ROLE-11 trial E also allows
//!   automatic merges with an unchanged patch and passing builds of the landing tree;
//! - where the repository names local build verdicts, each passed for this head on this
//!   `main`; then the branch is not brought up to date;
//! - it is not behind `main`, or `main` moved only in files it does not touch and in none of
//!   the global paths; otherwise it is brought up to date (and not merged: CI runs first);
//! - (ROLE-20) GitHub computed it `mergeable`, no check failed, every required check (`[github.gate.
//!   <repo>] checks`) is present and passed, and every other check run and commit status
//!   present is done and passed, except the `relax_optional` ones where it changes only
//!   relaxed paths and every `relax_required` check passed. `hosted = "advisory"` only
//!   waives hosted check requirements after all configured local build verdicts pass;
//! - no build output among its files and no local path among its added lines.
//!
//! The decision is [`decide`], a pure function over [`Facts`] that names the next fact it
//! needs; [`evaluate`] fetches facts until it decides, and acts unless it is a dry run.

// Share the Land prerequisites with dispatch through the gate interface.
pub(crate) use crate::land::check as land_check;

pub(crate) mod carry;
pub(crate) mod clean;
pub(crate) mod generated;
pub(crate) mod order;
pub(crate) mod owner_questions;
pub(crate) mod policy;
pub(crate) mod release;
pub(crate) mod signoff;
pub(crate) mod stack;
pub(crate) mod waiver;

pub use signoff::receipt_owner_approval;

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::Bus;
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Family, ReceiptKind, ReviewReceipt, Verdict};
use serde_json::Value;

use crate::builds::Requests;
pub use crate::builds::{GateBuilds, VerdictState};
use crate::exec::Gh;
use crate::forge::{self, Guarded, IssueRef, LandingTarget, ReviewThread, ReviewThreadComment};
pub use crate::forge::{
    ChangedPath, CheckRun, FileList, PrFile, PullRequest as Pr,
    github::{commit_statuses, compare_files, latest_checks, pr_files},
};
/// The provider that serves a repository, for the gate group's own reads (the pre-check).
pub(crate) use crate::forge::{Forge, for_repo as provider};
use crate::guard::Guard;
use crate::intent::{self, Change, Lander};
use crate::land::check::Compared;
use crate::landing::{self, Put, Verdict as Landing};
use crate::lock::LandLock;
use crate::merge::{self, Merge};
use crate::progress::{self, Progress};
use crate::tier::{self, LandingTier};
use crate::{Error, GateRules, Result, Settings, short, state};

fn resp(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

/// Report the checks at the judged head using forge links derived from the commit and run IDs.
pub(crate) fn advisory_report<F: Forge>(
    f: &Facts,
    rules: &GateRules,
    forge: &F,
    repo: &str,
) -> Option<String> {
    if !rules.hosted_advisory_after_builds() {
        return None;
    }
    let checks = f.checks.as_deref().expect("the gate read hosted checks");
    let commit = forge.commit_url(repo, &f.pr.head);
    let mut entries = checks
        .iter()
        .filter(|c| !c.passed())
        .map(|c| {
            let link = forge.check_url(repo, &f.pr.head, c);
            (&c.name, c.conclusion.as_deref().unwrap_or(&c.status), link)
        })
        .chain(
            rules
                .required_checks
                .iter()
                .filter(|n| !checks.iter().any(|c| &c.name == *n))
                .map(|n| (n, "missing", commit.clone())),
        );
    // Keep check text on one line and inside Markdown code spans in the landed note.
    let text = |s: &str, max| single_line(s, max).replace('`', r"\u{60}");
    let mut listed = entries
        .by_ref()
        .take(12)
        .map(|(name, state, link)| format!("`{}` (`{}`) <{link}>", text(name, 96), text(state, 32)))
        .collect::<Vec<_>>();
    let more = entries.count();
    if more > 0 {
        listed.push(format!("{more} more <{commit}>"));
    }
    Some(if listed.is_empty() {
        "hosted checks advisory".into()
    } else {
        format!("hosted checks advisory: {}", listed.join(", "))
    })
}

/// A capped comparison cannot establish that every changed path qualifies.
pub(crate) async fn skip_local_verdicts<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    base: &str,
    head: &str,
    patterns: &[regex::Regex],
) -> Result<bool> {
    let forge = forge::for_repo(gh, s, repo)?;
    skip_local_verdicts_with_forge(&forge, repo, base, head, patterns).await
}

pub(crate) async fn skip_local_verdicts_with_forge<F: Forge>(
    forge: &F,
    repo: &str,
    base: &str,
    head: &str,
    patterns: &[regex::Regex],
) -> Result<bool> {
    if patterns.is_empty() {
        return Ok(false);
    }
    Ok(every_path_matches(
        &comparison(forge, repo, base, head).await?,
        patterns,
    ))
}

/// Path exceptions use the exact pair and the forge's completeness limit.
/// A truncated or oversized response proves neither exception.
pub(crate) async fn comparison<F: Forge>(
    forge: &F,
    repo: &str,
    base: &str,
    head: &str,
) -> Result<Vec<forge::ChangedPath>> {
    policy::comparison_paths(forge.compare_changes(repo, base, head).await)
}

/// Whether every changed path, and each rename's or copy's old one, matches a pattern;
/// none changed is not.
pub(crate) fn every_path_matches(
    files: &[crate::forge::ChangedPath],
    patterns: &[regex::Regex],
) -> bool {
    let matches = |name: Option<&str>| {
        name.is_some_and(|s| !s.is_empty() && patterns.iter().any(|pattern| pattern.is_match(s)))
    };
    !patterns.is_empty()
        && !files.is_empty()
        // Git with --no-renames and Forgejo report a deletion and an
        // addition. Count both changed names when GitHub or -M pairs them.
        && crate::land::history::below_compare_limit(
            files.len() + files.iter().filter(|f| f.status == "renamed").count(),
        )
        && files.iter().all(|f| {
            matches(Some(&f.path))
                && match f.status.as_str() {
                    "renamed" | "copied" => matches(f.previous_path.as_deref()),
                    "added" | "modified" | "removed" | "changed" => {
                        f.previous_path.is_none() || matches(f.previous_path.as_deref())
                    }
                    _ => false,
                }
        })
}

/// Added lines of a unified diff that match any pattern.
pub fn lines_matching(diff: &str, patterns: &[regex::Regex]) -> usize {
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .filter(|l| patterns.iter().any(|p| p.is_match(l)))
        .count()
}

/// One local build verdict: its name and what it is for this head on this main.
pub type VerdictResult = (String, VerdictState);

/// A review receipt as the gate saw it: the seat that sent the note, and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenReceipt {
    /// Original HGL_NOTES sequence, preserved across routed copies.
    pub source_seq: u64,
    pub sender: String,
    pub receipt: ReviewReceipt,
}

pub(crate) fn clean_at_head<'a>(
    seen: &'a [SeenReceipt],
    head: &'a str,
) -> impl Iterator<Item = (u64, &'a str)> {
    seen.iter()
        .filter(move |r| r.receipt.verdict == Verdict::Clean && r.receipt.head == head)
        .map(|r| (r.source_seq, r.sender.as_str()))
}

/// Everything the gate may read. `None` is not fetched yet.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub pr: Pr,
    pub main: Option<String>,
    /// The proposed main for a train evaluation.
    pub verdict_base: Option<String>,
    /// Git's prediction for the exact train pair, when checked before a build or after a refusal.
    pub train_conflict: bool,
    pub threads: Option<BlockingThreads>,
    /// How many commits `main` has that the head does not.
    pub behind: Option<u64>,
    /// An open PR contributing unlanded commits at this position, once checked.
    pub predecessor: Option<Option<u64>>,
    /// Parents of the pull request's head.
    pub parents: Option<Vec<String>>,
    pub verdicts: Option<Vec<VerdictResult>>,
    pub checks: Option<Vec<CheckRun>>,
    /// The pull request's files since the merge base, and `main`'s.
    pub mine: Option<FileList>,
    pub theirs: Option<FileList>,
    /// Exact main...head comparison for path exceptions, independent of PR hygiene.
    pub comparison: Option<Vec<forge::ChangedPath>>,
    pub pr_files: Option<Vec<PrFile>>,
    /// The pull request's diff, or why it could not be read.
    pub diff: Option<std::result::Result<String, String>>,
    /// Where the head merges `main` into a reviewed parent: the pull request's files since
    /// the merge base of that parent, and what `main` gained since then.
    pub update_files: Option<(FileList, FileList)>,
    /// Receipts for this PR, with clean delta receipts restricted to bases on actual main.
    pub receipts: Option<std::result::Result<Vec<SeenReceipt>, String>>,
    pub(crate) signoff: Option<signoff::Signoff>,
    /// The files the head changes against its merge base with `main`, read with Git, for
    /// `signoff_paths` ([`signoff::needed`]); `Err`: why they were not read.
    pub signoff_files: Option<std::result::Result<Vec<forge::ChangedPath>, String>>,
    pub(crate) owner_question: Option<Option<owner_questions::OwnerQuestion>>,
    pub author_seats: BTreeSet<String>,
    /// The model families of the task's authors, or why they could not be read.
    pub authors: Option<std::result::Result<Vec<Family>, String>>,
    pub(crate) verified: Option<policy::VerifiedReviews>,
    /// The verified first-parent chain, excluding the head and ending at the reviewed commit.
    pub receipt_carry: Option<std::result::Result<Option<Vec<String>>, String>>,
    /// Only requested after the other carry rules have failed.
    pub(crate) same_patch: Option<std::result::Result<Option<carry::SamePatch>, String>>,
    /// The repository's declared generated files, read with the receipts (hgl-ai#1750).
    /// Empty: no declaration, and the carry is as it was.
    pub(crate) declared: Vec<hgl_ai_build_client::recipe::Generated>,
    /// A chain that carries only over declared generated files, or why it was not checked.
    pub(crate) generated_carry:
        Option<std::result::Result<Option<generated::GeneratedCarry>, String>>,
    /// What the gate's builds prove of that chain's checks.
    pub(crate) generated_proof: Option<generated::Proof>,
    pub tier: Option<LandingTier>,
    /// Declared closing issues resolved for this PR (`--closes`, ledger, trees, branch, `Closes-task:`).
    pub declared_closing: Option<Box<[IssueRef]>>,
    /// Any PR-body/title closing-keyword refusal (`Some(None)`: clear).
    pub closing_block: Option<Option<Box<str>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Main,
    Tier,
    Unresolved,
    Behind,
    Predecessor,
    Parents,
    Verdicts,
    Checks,
    CompareFiles,
    Comparison,
    PrFiles,
    Diff,
    UpdateFiles,
    Receipts,
    Signoff,
    SignoffFiles,
    OwnerQuestion,
    Authors,
    ReceiptCarry,
    SamePatch,
    /// hgl-ai#1750: the chain over declared generated files.
    GeneratedCarry,
    /// hgl-ai#1750: the builds' proof of its checks.
    GeneratedProof,
    ClosingKeywords,
}

pub(crate) use hgl_ai_forge::RECEIPT_CARRY_REPO;

/// The controller's options for the requested head.
#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    /// Main pinned by the fixed-command helper. Its requested head can advance by a verified update.
    pub pinned_main: Option<[u8; 40]>,
    /// The service's checked trigger and local Git result (#2120).
    pub checked_ask: Option<crate::land::service::CheckedAsk>,
    /// Evaluate explicit failures even while review or receipt carry is pending.
    pub train: bool,
    pub hygiene_read: bool,
    pub no_update: bool,
    /// Override the task used to find author families. Defaults to the registered PR task.
    pub closes: Option<u64>,
    /// A pull request the tool made, not an agent (the wrapper's pin pull requests): it has
    /// no author family for a review receipt to differ from, so none is asked for.
    pub tool_made: bool,
    /// The landing's deadline: the latest an accepted merge is polled until, and no later
    /// than the landing lock's lease from the merge; else [`crate::merge::POLL_LIMIT`]
    /// from the merge ([`crate::merge::until`]). A pinned helper reserves the final
    /// poll interval for reconciliation within this deadline.
    pub merge_until: Option<tokio::time::Instant>,
    /// Drive the scripted GitHub poll independently of live JetStream I/O.
    #[cfg(test)]
    pub(crate) merge_poll_ticks: Option<usize>,
    /// The steps the landing does after a merge: what a `PARTIAL` right after it names.
    pub after: AfterSteps,
    /// Who lands: the owner the intent names ([`crate::intent`]).
    pub by: Lander,
}

/// Which of the optional steps after a merge a landing does (`landed.log` and `main` are
/// always done).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AfterSteps {
    /// The `landed` notes.
    pub notes: bool,
    /// Their GitHub comment.
    pub comment: bool,
    /// The wrapper's pins (`gh land` of a repository they follow).
    pub pins: bool,
}

impl Default for AfterSteps {
    fn default() -> Self {
        AfterSteps {
            notes: true,
            comment: true,
            pins: false,
        }
    }
}

/// The steps after the merge in `steps` that `p` does not show done, as a phrase ("main
/// and the comment are"); with every step done, only the record is left to delete.
pub(crate) fn left_of(p: Option<&Progress>, steps: AfterSteps, wrapper: &str) -> String {
    let mut all = vec![
        (progress::LANDED_LOG, state::KEY_LANDED.to_string()),
        (progress::MAIN, state::KEY_MAIN.to_string()),
        (progress::CONFIG, "repository configuration".into()),
    ];
    if steps.notes {
        all.push((progress::NOTES, "the landed notes".into()));
    }
    if steps.comment {
        all.push((progress::COMMENT, "the comment".into()));
    }
    if steps.pins {
        all.push((progress::PINS, format!("the {wrapper} pins")));
    }
    let left: Vec<String> = all
        .into_iter()
        .filter(|(step, _)| !p.is_some_and(|p| p.has(step)))
        .map(|(_, name)| name)
        .collect();
    match left.as_slice() {
        [] => "its record is".to_string(),
        [one] if steps.pins && one.ends_with(" pins") => format!("{one} are"),
        [one] => format!("{one} is"),
        [init @ .., last] => format!("{} and {last} are", init.join(", ")),
    }
}

/// The last word of a gate line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Merged,
    AlreadyMerged,
    /// Merged by an earlier attempt, whose steps after the merge this one finished.
    Resumed,
    /// Merged, but a step after the merge is not done; the same command finishes it.
    Partial,
    Updated,
    Wait,
    Blocked,
    Behind,
    /// GitHub shows the pull request conflicting with `main` (`DIRTY`). With `Behind`, a
    /// matter of position: a train builds the branch again (hgl-ai#231).
    Conflict,
    /// `HGL_STATE/hold` is active (`gh land`: still at the deadline): no merge request, no
    /// read that changes the landing record, the record as it is.
    Hold,
    /// Dry run: the gate is satisfied and it would merge.
    WouldMerge,
    /// Dry run: it would bring the branch up to date.
    WouldUpdate,
}

fn is_landed_kind(kind: Kind) -> bool {
    matches!(kind, Kind::Merged | Kind::AlreadyMerged | Kind::Resumed)
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Merged | Kind::AlreadyMerged | Kind::Resumed => "MERGED",
            Kind::Partial => "PARTIAL",
            Kind::Updated => "UPDATED",
            Kind::Wait => "WAIT",
            Kind::Blocked => "BLOCKED",
            Kind::Behind => "BEHIND",
            Kind::Conflict => "CONFLICT",
            Kind::Hold => "HOLD",
            Kind::WouldMerge => "WOULD-MERGE",
            Kind::WouldUpdate => "WOULD-UPDATE",
        }
    }
    /// Whether the gate is satisfied (exit 0).
    pub fn satisfied(self) -> bool {
        matches!(
            self,
            Kind::Merged | Kind::AlreadyMerged | Kind::Resumed | Kind::WouldMerge
        )
    }
    /// Merged by this command, or its landing finished by it.
    pub fn landed(self) -> bool {
        matches!(self, Kind::Merged | Kind::Resumed)
    }
}

/// Bounded reasons that can be recorded and sent to the author on departure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateFailure {
    Blocked,
    Review,
    Findings,
    Unresolved,
    ChecksFailed,
    BuildFailed,
    BuildNotRun,
    Stacked,
}

impl GateFailure {
    pub(crate) fn carries_ready(self) -> bool {
        matches!(
            self,
            Self::Unresolved | Self::ChecksFailed | Self::BuildNotRun | Self::Stacked
        )
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Stacked => "stack predecessor has not landed",
            Self::Blocked => "gate blocked",
            Self::Review => "review receipt rejected",
            Self::Findings => "review findings",
            Self::Unresolved => "unresolved review threads",
            Self::ChecksFailed => "checks failed",
            Self::BuildFailed => "local build failed",
            Self::BuildNotRun => "local build did not run",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub(crate) failure: GateFailure,
    /// Its status: read-only ([`Outcome::kind`]), so a landed kind exists only with its
    /// [`LandedMerge`].
    kind: Kind,
    /// One line, ending in the kind's word.
    pub line: String,
    /// Whether waiting may change it (a landing loop tries again).
    pub retry: bool,
    merge_commit: Option<String>,
    /// A retryable WAIT after GitHub evidenced a merge at this outcome's head.
    pub(crate) waiting_after_merge: bool,
    /// The head the gate judged.
    head: String,
    /// What a landed kind (`Merged`, `AlreadyMerged`, `Resumed`) stands on; only
    /// [`Outcome::landed`] sets it.
    landed: Option<LandedMerge>,
    /// The gate got past the threads and the receipt (ROLE-11) at this head:
    /// what is left is position (behind, conflicts), checks, builds and the merge
    /// ([`Outcome::approved`]).
    approved: bool,
    pub(crate) waiting_for_verdict: bool,
    pub(crate) missing_platforms: Vec<hgl_ai_proto::build::Platform>,
}

pub use crate::landing::LandedMerge;

/// An outcome that is landed (`Merged`, `AlreadyMerged`, `Resumed`) on its
/// [`LandedMerge`]: only [`Outcome::into_landed`] makes one, so a success that names a merge
/// (a pin landed, say) cannot be built from any other outcome.
///
/// An outcome's status, head and merge are read-only:
///
/// ```
/// use hgl_ai_gh::gate::{Kind, Outcome};
/// let o = Outcome::new(Kind::Blocked, "x BLOCKED".into(), false, "h");
/// assert!(!o.satisfied() && o.into_landed().is_err());
/// ```
///
/// ```compile_fail
/// use hgl_ai_gh::gate::{Kind, Outcome};
/// let mut o = Outcome::new(Kind::Blocked, "x BLOCKED".into(), false, "h");
/// o.kind = Kind::AlreadyMerged;
/// ```
///
/// A pin landed only from a landed outcome:
///
/// ```compile_fail
/// use hgl_ai_gh::gate::{Kind, Outcome};
/// let o = Outcome::new(Kind::Blocked, "x BLOCKED".into(), false, "h");
/// let _ = hgl_ai_gh::pins::Synced::Landed(o);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedOutcome(Outcome);

impl LandedOutcome {
    pub fn outcome(&self) -> &Outcome {
        &self.0
    }
    pub fn merge(&self) -> &LandedMerge {
        self.0
            .landed
            .as_ref()
            .expect("a landed outcome has its merge")
    }
}

impl Outcome {
    /// Any outcome but a landed one, which needs [`Outcome::landed`].
    pub fn new(kind: Kind, line: String, retry: bool, head: &str) -> Outcome {
        assert!(
            !is_landed_kind(kind),
            "{kind:?} is built only by Outcome::landed, from a LandedMerge"
        );
        Outcome {
            kind,
            line,
            retry,
            merge_commit: None,
            head: head.to_string(),
            waiting_after_merge: false,
            landed: None,
            approved: false,
            waiting_for_verdict: false,
            missing_platforms: Vec::new(),
            failure: GateFailure::Blocked,
        }
    }

    /// The same outcome, the gate past the threads and the receipt.
    pub(crate) fn approve(mut self) -> Outcome {
        self.approved = true;
        self
    }

    /// The same outcome, approved as the one it stands for was (a PARTIAL of a merge the
    /// gate approved keeps that approval).
    pub(crate) fn approved_as(mut self, approved: bool) -> Outcome {
        self.approved |= approved;
        self
    }

    /// Whether the gate got past the threads and the receipt (ROLE-11) at
    /// [`Outcome::head`]: a train takes a pull request in on `approved` and not BLOCKED
    /// (hgl-ai#231). Always `false` for an outcome the gate did not decide (the landing
    /// verdict's on entry, HOLD before the gate).
    pub fn approved(&self) -> bool {
        self.approved
    }

    /// A landed outcome (`Merged`, `AlreadyMerged`, `Resumed`), standing on `m`.
    pub fn landed(kind: Kind, line: String, m: &LandedMerge) -> Outcome {
        assert!(is_landed_kind(kind), "{kind:?} is not a landed kind");
        Outcome {
            kind,
            line,
            retry: false,
            merge_commit: Some(m.merge().to_string()),
            head: m.head().to_string(),
            waiting_after_merge: false,
            landed: Some(m.clone()),
            approved: false,
            waiting_for_verdict: false,
            missing_platforms: Vec::new(),
            failure: GateFailure::Blocked,
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }
    /// The head the gate judged (for a landed outcome, the merged one).
    pub fn head(&self) -> &str {
        &self.head
    }
    /// The merge commit, for a landed or a `PARTIAL` outcome.
    pub fn merge_commit(&self) -> Option<&str> {
        self.merge_commit.as_deref()
    }
    /// Whether the gate is satisfied (exit 0): a landed kind only with its merge.
    pub fn satisfied(&self) -> bool {
        match self.kind {
            k if is_landed_kind(k) => self.landed_merge().is_some(),
            k => k.satisfied(),
        }
    }
    /// Merged by this command, or its landing finished by it, on a confirmed merge.
    pub fn is_landed(&self) -> bool {
        self.kind.landed() && self.landed_merge().is_some()
    }
    /// The same merge, now `PARTIAL`: a step after it is not done (`line` says which).
    pub(crate) fn into_partial(self, line: String) -> Outcome {
        Outcome {
            kind: Kind::Partial,
            line,
            retry: false,
            merge_commit: self.merge_commit,
            head: self.head,
            waiting_after_merge: false,
            landed: None,
            approved: self.approved,
            waiting_for_verdict: false,
            missing_platforms: Vec::new(),
            failure: GateFailure::Blocked,
        }
    }
    /// A landed outcome as such, or the outcome back when it is none.
    pub fn into_landed(self) -> std::result::Result<LandedOutcome, Box<Outcome>> {
        if self.landed_merge().is_some() {
            Ok(LandedOutcome(self))
        } else {
            Err(Box::new(self))
        }
    }
    /// The merge a landed outcome stands on; `None` for any other.
    pub fn landed_merge(&self) -> Option<&LandedMerge> {
        self.landed.as_ref().filter(|_| is_landed_kind(self.kind))
    }
    /// A step after the merge failed with `e`: `PARTIAL` (exit 3), naming the merge, what is
    /// left (`left`, a phrase: "main and the landed notes are") and the error; the same
    /// command finishes it. An unreachable hub stays the error (exit 10).
    pub(crate) fn partial(
        repo: &str,
        number: u64,
        head: &str,
        merge: Option<&str>,
        left: &str,
        e: Error,
    ) -> Result<Outcome> {
        if matches!(e, Error::Bus(hgl_ai_bus::BusError::Unreachable { .. })) {
            return Err(e);
        }
        let at = merge
            .filter(|m| !m.is_empty())
            .map(|m| format!(" at {}", short(m)))
            .unwrap_or_default();
        // Fenced or the lease gone: another holder may have the landing now; said so, the
        // merge evidence kept (r5's findings 2 and 13 on #257).
        let then = if matches!(e, Error::LeaseLost(_)) {
            "the landing lock was lost; its next holder finishes it, or the same command once the lock is free"
        } else {
            "run the same command again to finish"
        };
        let error = crate::land::status_line(&e.to_string());
        let mut o = Outcome::new(
            Kind::Partial,
            format!(
                "{repo} #{number} is merged{at}, but {left} not done ({error}); {then} PARTIAL"
            ),
            false,
            head,
        );
        o.merge_commit = merge.filter(|m| !m.is_empty()).map(String::from);
        Ok(o)
    }
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "outcome": self.kind.word(),
            "line": self.line,
            "head": self.head,
            "merge_commit": self.merge_commit,
            "approved": self.approved,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Need(Need),
    /// A fact needed once the gate has approved (past the threads and the
    /// receipt): a read stopped for it keeps the approval (r5's finding 12 on #257).
    NeedApproved(Need),
    Done(Outcome),
    /// Bring the branch up to date; the line so far.
    Update(String),
    /// Merge at the head; the line so far.
    Merge(String),
}

macro_rules! need {
    ($e:expr, $n:expr) => {
        match &$e {
            Some(v) => v,
            None => return Step::Need($n),
        }
    };
}

fn snapshot<'a>(f: &'a Facts, repo: &'a str, rules: &'a GateRules) -> policy::Snapshot<'a> {
    policy::Snapshot {
        repo,
        pr: f.pr.number,
        head: &f.pr.head,
        main: f.main.as_deref(),
        reviews: review_evidence(f),
        required: &rules.verdicts,
        states: f.verdicts.as_deref(),
        skipped: rules.verdicts_skipped,
        comparison: f.comparison.as_deref().unwrap_or_default(),
        checks: f.checks.as_deref(),
    }
}

/// The gate's decision over what is known so far.
pub fn decide(f: &Facts, repo: &str, asked: &str, rules: &GateRules, opts: &Opts) -> Step {
    let pr = &f.pr;
    let evidence = snapshot(f, repo, rules);
    let head = evidence.head;
    let done =
        |kind: Kind, line: String, retry: bool| Step::Done(Outcome::new(kind, line, retry, head));
    let blocked = |failure: GateFailure, line: String, retry: bool| {
        let mut outcome = Outcome::new(Kind::Blocked, line, retry, head);
        outcome.failure = failure;
        Step::Done(outcome)
    };
    let tiered = policy::tiered(evidence.repo, &pr.branch);
    let prefix = if tiered {
        format!("{repo} #{}", evidence.pr)
    } else {
        let branch = single_line(&pr.branch, 160);
        format!("{repo} #{} {branch}", evidence.pr)
    };
    // The gate decides only on a read the landing's verdict was MERGE on ([`evaluate`]),
    // never a merged one: a merge is the verdict's to judge, not the gate's.
    if pr.merged {
        return done(
            Kind::Blocked,
            format!("{prefix} merged; the landing's verdict judges a merge, not the gate BLOCKED"),
            false,
        );
    }
    if pr.state != "open" {
        return done(
            Kind::Blocked,
            format!("{prefix} {} closed BLOCKED", pr.state),
            false,
        );
    }
    if pr.held {
        return done(
            Kind::Blocked,
            format!("{prefix} {} BLOCKED", crate::forge::LANDING_HOLD),
            false,
        );
    }
    let main = need!(f.main, Need::Main).as_str();
    if head != asked {
        if f.verdict_base.is_some() || pr.branch.starts_with("release-bump/") {
            return done(Kind::Blocked, format!("{prefix} head moved BLOCKED"), false);
        }
        let parents = need!(f.parents, Need::Parents);
        if !(parents.len() == 2 && parents[0] == asked && parents[1] == main) {
            let line = format!(
                "{prefix} head {} is not {} nor its merge with main {}: head moved BLOCKED",
                short(head),
                short(asked),
                short(main)
            );
            return done(Kind::Blocked, line, false);
        }
    }
    let hosted = evidence.hosted(rules.into());
    let threads = need!(f.threads, Need::Unresolved);
    let unresolved = threads.other + threads.bot_at(head);
    let mut behind = *need!(f.behind, Need::Behind);
    let ms = pr.mergeable_state.clone();
    let mut line = format!(
        "{prefix} {ms} head {} unresolved {unresolved} behind {behind}",
        short(head)
    );
    if pr.base != "main" {
        return done(
            Kind::Blocked,
            format!("{line} base {} BLOCKED", pr.base),
            false,
        );
    }
    if unresolved != 0 {
        return blocked(
            GateFailure::Unresolved,
            format!("{line} unresolved threads BLOCKED"),
            false,
        );
    }
    if pr.draft {
        return done(Kind::Blocked, format!("{line} draft BLOCKED"), false);
    }
    if tiered && pr.base == "main" && !pr.draft {
        let reason = match *need!(f.tier, Need::Tier) {
            LandingTier::Labeled(_) | LandingTier::RecordedBump => Ok(()),
            LandingTier::Missing(minimum) => {
                Err(format!("missing tier label (minimum tier-{minimum})"))
            }
            LandingTier::TooLow { label, minimum } => {
                Err(format!("tier-{label} is below computed tier-{minimum}"))
            }
            LandingTier::Moved => {
                return done(
                    Kind::Wait,
                    format!("{prefix} pull request or main moved while checking the tier WAIT"),
                    true,
                );
            }
        };
        if let Err(why) = reason {
            return done(Kind::Blocked, format!("{prefix} {why} BLOCKED"), false);
        }
    }
    let needs_receipt = policy::needs_receipt(rules.receipt, opts.tool_made, f.tier);
    if let Some(n) = need!(f.predecessor, Need::Predecessor) {
        return blocked(
            GateFailure::Stacked,
            format!("{line} stacked on #{n} (not landed) BLOCKED"),
            false,
        );
    }
    if rules.owner_bar {
        if let Some(question) = need!(f.owner_question, Need::OwnerQuestion) {
            return done(
                Kind::Blocked,
                format!("{line} {} BLOCKED", question.reason()),
                true,
            );
        }
        let need = if rules.signoff_paths.is_empty() {
            signoff::SignoffNeed::Every
        } else {
            let files = need!(f.signoff_files, Need::SignoffFiles);
            signoff::needed(
                true,
                &rules.signoff_paths,
                files.as_deref().map_err(String::as_str),
            )
        };
        if !need.required() {
            line.push_str(" sign-off not needed (no file under signoff_paths)");
        } else {
            match need!(f.signoff, Need::Signoff) {
                signoff::Signoff::Missing => {
                    return done(
                        Kind::Blocked,
                        format!(
                            "{line} needs architect sign-off or owner approval at the head BLOCKED"
                        ),
                        true,
                    );
                }
                signoff::Signoff::Unverified(e) => {
                    return done(
                        Kind::Blocked,
                        format!(
                            "{line} architect sign-off carry could not be checked ({e}) BLOCKED"
                        ),
                        true,
                    );
                }
                signoff::Signoff::Owner => line.push_str(" owner sign-off"),
                signoff::Signoff::Architect(_) => line.push_str(" architect sign-off"),
            }
        }
    }
    if opts.train {
        if !rules.verdicts.is_empty() {
            need!(f.verdicts, Need::Verdicts);
            if let Some((failure, _)) = evidence.builds().failure(f.train_conflict) {
                return blocked(
                    failure,
                    format!("{prefix} {} BLOCKED", failure.reason()),
                    false,
                );
            }
        }
        // Let an advisory repository obtain its local verdicts even if hosted CI has failed.
        if !hosted.advisory && hosted.unread {
            return Step::Need(Need::Checks);
        }
        if !hosted.failed.is_empty() {
            return blocked(
                GateFailure::ChecksFailed,
                format!("{prefix} checks failed BLOCKED"),
                false,
            );
        }
    }
    let mut carried = None;
    let mut generated_line = None;
    let mut patch = None;
    if needs_receipt {
        let mut excluded = need!(f.authors, Need::Authors).clone();
        if let (Ok(families), Some(signoff)) = (&mut excluded, &f.signoff) {
            signoff.add_families(families);
        }
        let authors = &excluded;
        let receipts = need!(f.receipts, Need::Receipts);
        match explain_receipt(authors, receipts, head, evidence.at_head()) {
            Ok(r) => line.push_str(&format!(
                " reviewed head receipt {}/{}",
                r.receipt.reviewer, r.receipt.family
            )),
            Err((mut why, retry)) => {
                let can_carry = evidence.reviews.can_carry(head);
                if can_carry && let [parent, merged] = need!(f.parents, Need::Parents).as_slice() {
                    let mut parent_review = None;
                    if repo != RECEIPT_CARRY_REPO
                        && merged == main
                        && let Ok(r) =
                            explain_receipt(authors, receipts, parent, evidence.reviews.at(parent))
                    {
                        let (mine, theirs) = need!(f.update_files, Need::UpdateFiles);
                        if let Some(w) = moved_in(mine, theirs, &rules.global_paths) {
                            why.push_str(&format!(
                                "; the reviewed parent is not enough: main moved in {w} since {}",
                                short(parent)
                            ));
                        } else {
                            parent_review = Some(r);
                        }
                    }
                    if repo == RECEIPT_CARRY_REPO || parent_review.is_some() {
                        match need!(f.receipt_carry, Need::ReceiptCarry) {
                            Ok(Some(ancestors)) => {
                                if let Some(commit) =
                                    ancestors.iter().find(|sha| threads.bot_at(sha) != 0)
                                {
                                    return blocked(
                                        GateFailure::Unresolved,
                                        format!(
                                            "{line} unresolved bot P0/P1 threads at carried commit {} BLOCKED",
                                            short(commit)
                                        ),
                                        false,
                                    );
                                }
                                carried = ancestors.last();
                                line.push_str(" reviewed parent");
                                if let Some(r) = parent_review {
                                    line.push_str(&format!(
                                        " receipt {}/{}",
                                        r.receipt.reviewer, r.receipt.family
                                    ));
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                return done(
                                    Kind::Blocked,
                                    format!(
                                        "{line} ROLE-11: receipt carry could not be checked ({e}) BLOCKED"
                                    ),
                                    false,
                                );
                            }
                        }
                    }
                }
                // hgl-ai#1750: a change in declared generated files alone carries when the
                // step that checks them passed in a build of the tree that lands.
                if carried.is_none() && !f.declared.is_empty() && can_carry {
                    match need!(f.generated_carry, Need::GeneratedCarry) {
                        Ok(Some(g)) => {
                            if let Some(commit) =
                                g.ancestors.iter().find(|sha| threads.bot_at(sha) != 0)
                            {
                                return blocked(
                                    GateFailure::Unresolved,
                                    format!(
                                        "{line} unresolved bot P0/P1 threads at carried commit {} BLOCKED",
                                        short(commit)
                                    ),
                                    false,
                                );
                            }
                            let _ = need!(f.verdicts, Need::Verdicts);
                            match need!(f.generated_proof, Need::GeneratedProof) {
                                generated::Proof::Passed(checks) => {
                                    let reviewed = g.ancestors.last().map_or("", String::as_str);
                                    let ran: Vec<String> = checks
                                        .iter()
                                        .map(|c| {
                                            format!(
                                                "{} in build {} ({}) on tree {}",
                                                c.step,
                                                c.build,
                                                c.verdict,
                                                short(&c.tree)
                                            )
                                        })
                                        .collect();
                                    generated_line = Some(format!(
                                        " receipt carried from {reviewed} over generated files {}: checked by step {} (hgl-ai#1750)",
                                        single_line(&g.files.join(","), 256),
                                        single_line(&ran.join("; "), 512)
                                    ));
                                    carried = g.ancestors.last();
                                }
                                generated::Proof::Waiting(open) => {
                                    let mut outcome = Outcome::new(
                                        Kind::Wait,
                                        format!(
                                            "{line} receipt carry over generated files {} waits for the build of step {}: {} WAIT",
                                            single_line(&g.files.join(","), 256),
                                            single_line(&g.steps.join(","), 128),
                                            single_line(open, 256)
                                        ),
                                        true,
                                        head,
                                    );
                                    outcome.waiting_for_verdict = true;
                                    return Step::Done(outcome);
                                }
                                generated::Proof::Refused(no) => why.push_str(&format!(
                                    "; generated files {} do not carry: {}",
                                    single_line(&g.files.join(","), 256),
                                    single_line(no, 512)
                                )),
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            return done(
                                Kind::Blocked,
                                format!(
                                    "{line} ROLE-11: receipt carry over generated files could not be checked ({e}) BLOCKED"
                                ),
                                false,
                            );
                        }
                    }
                }
                if carried.is_none()
                    && rules.carry_same_patch
                    && !rules.verdicts.is_empty()
                    && f.verdict_base.as_deref().is_none_or(|base| base == main)
                    && can_carry
                    && matches!(f.parents.as_deref(), Some([_, _]))
                {
                    match need!(f.same_patch, Need::SamePatch) {
                        Ok(Some(proof)) => {
                            if let Some(commit) =
                                proof.ancestors.iter().find(|sha| threads.bot_at(sha) != 0)
                            {
                                return blocked(
                                    GateFailure::Unresolved,
                                    format!(
                                        "{line} unresolved bot P0/P1 threads at carried commit {} BLOCKED",
                                        short(commit)
                                    ),
                                    false,
                                );
                            }
                            need!(f.verdicts, Need::Verdicts);
                            let builds = evidence.builds();
                            if let Some((failure, detail)) = builds.failure(f.train_conflict) {
                                return blocked(
                                    failure,
                                    format!("{line} {}: {detail} BLOCKED", failure.reason()),
                                    false,
                                );
                            }
                            if !builds.pending.is_empty() {
                                let mut outcome = Outcome::new(
                                    Kind::Wait,
                                    format!(
                                        "{line} same patch waits for the landing tree builds WAIT"
                                    ),
                                    true,
                                    head,
                                );
                                outcome.waiting_for_verdict = true;
                                return Step::Done(outcome);
                            }
                            if evidence.patch_passed(proof) {
                                patch = Some(proof);
                                carried = proof.ancestors.last();
                            } else {
                                why.push_str(
                                    "; same patch requires passing builds of the landing tree",
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            why.push_str(&format!("; same patch could not be verified ({e})"))
                        }
                    }
                }
                if carried.is_none() {
                    return blocked(
                        if evidence.at_head().verdict() == Some(Verdict::Findings) {
                            GateFailure::Findings
                        } else {
                            GateFailure::Review
                        },
                        format!("{line} reviewed no {why} BLOCKED"),
                        retry,
                    );
                }
            }
        }
    }
    // Approved: past the threads and the receipt. A conflicting PR is approved and
    // conflicting, so the train can route a merge-only sendback.
    let done = |kind: Kind, line: String, retry: bool| {
        Step::Done(Outcome::new(kind, line, retry, head).approve())
    };
    // Every fact needed from here on is needed by an approved gate.
    macro_rules! need {
        ($e:expr, $n:expr) => {
            match &$e {
                Some(v) => v,
                None => return Step::NeedApproved($n),
            }
        };
    }
    let git_clean = opts
        .checked_ask
        .is_some_and(|proof| proof.git_clean(head, main));
    if (ms == "DIRTY" && !git_clean) || f.train_conflict {
        return done(Kind::Conflict, format!("{line} conflicts CONFLICT"), false);
    }
    if rules.verdicts_skipped {
        line.push_str(" local-verdicts-skipped:paths-only");
    }
    if !rules.verdicts.is_empty() {
        need!(f.verdicts, Need::Verdicts);
        let builds = evidence.builds();
        if !builds.failed.is_empty() {
            let failed = builds.failed.iter().map(|(_, d)| *d).collect::<Vec<_>>();
            return done(
                Kind::Blocked,
                format!("{line} local build failed: {} BLOCKED", failed.join(";")),
                false,
            );
        }
        if !builds.not_run.is_empty() {
            let not_run = builds
                .not_run
                .iter()
                .map(|(n, d)| format!("{n} {d}"))
                .collect::<Vec<_>>();
            return done(
                Kind::Blocked,
                format!("{line} local build not run: {} BLOCKED", not_run.join("; ")),
                false,
            );
        }
        let names = builds.pending;
        if !names.is_empty() {
            let details = builds
                .building
                .into_iter()
                .chain(
                    builds
                        .missing
                        .into_iter()
                        .filter_map(|(name, d)| Some((name, d?))),
                )
                .map(|(name, d)| format!("{name}: {d}"))
                .collect::<Vec<_>>();
            let details = if details.is_empty() {
                String::new()
            } else {
                format!(" [{}]", details.join("; "))
            };
            let mut outcome = Outcome::new(
                Kind::Wait,
                format!(
                    "{line} no-local-build-verdict ({}){details} WAIT",
                    names.join(",")
                ),
                true,
                head,
            )
            .approve();
            outcome.waiting_for_verdict = true;
            return Step::Done(outcome);
        }
        // The build covered the landing base, so the branch is already validated for it.
        let base = f.verdict_base.as_deref().unwrap_or(main);
        line.push_str(&format!(" local-build-pass-on-main-{}", short(base)));
        behind = 0;
    }
    if behind != 0 {
        let mine = need!(f.mine, Need::CompareFiles);
        let theirs = need!(f.theirs, Need::CompareFiles);
        match moved_in(mine, theirs, &rules.global_paths) {
            None => {
                line.push_str(" behind-in-untouched-files-only");
                behind = 0;
            }
            Some(w) => line.push_str(&format!(" main-moved-in: {w}")),
        }
    }
    if behind != 0 && opts.no_update {
        return done(Kind::Behind, format!("{line} BEHIND"), false);
    }
    if behind != 0 {
        return Step::Update(line);
    }
    // ROLE-20. Judge the checks before submitting the approval that GitHub requires.
    let checks = need!(f.checks, Need::Checks);
    let failed = &hosted.failed;
    if !failed.is_empty() {
        let what = if rules.verdicts.is_empty() {
            "checks failed"
        } else {
            "local build passed but hosted checks failed"
        };
        return done(
            Kind::Blocked,
            format!(
                "{line} {what}: {} BLOCKED",
                single_line(&failed.join(","), 512)
            ),
            false,
        );
    }
    if pr.mergeable != Some(true) && !git_clean {
        let m = match pr.mergeable {
            None => "not computed yet",
            _ => "false",
        };
        return done(Kind::Wait, format!("{line} mergeable {m} WAIT"), true);
    }
    if !hosted.advisory {
        let missing = &hosted.absent;
        if !missing.is_empty() {
            return done(
                Kind::Wait,
                format!(
                    "{line} required-checks-missing: {} WAIT",
                    single_line(&missing.join(","), 512)
                ),
                true,
            );
        }
        if hosted.needs_paths {
            need!(f.comparison, Need::Comparison);
        }
        let open = &hosted.open;
        if !open.is_empty() {
            return done(
                Kind::Wait,
                format!(
                    "{line} checks-not-done: {} WAIT",
                    single_line(&open.join(","), 512)
                ),
                true,
            );
        }
        if hosted.relaxed {
            line.push_str(" relaxed-paths-only:not-waiting-for-optional-checks");
        }
        line.push_str(&format!(
            " checks {}/{} passed",
            hosted.passed,
            checks.len()
        ));
    }
    if let Some(patch) = patch {
        line.push(' ');
        line.push_str(&patch.line());
    } else if let Some(generated) = generated_line {
        line.push_str(&generated);
    } else if let Some(from) = carried.filter(|_| repo == RECEIPT_CARRY_REPO) {
        line.push_str(&format!(" receipt carried from {from} (verified merge)"));
    }
    let files = need!(f.pr_files, Need::PrFiles);
    let diff = need!(f.diff, Need::Diff);
    let bad_files: Vec<&str> = files
        .iter()
        .filter(|f| {
            f.status != "removed" && rules.hygiene_files.iter().any(|r| r.is_match(&f.name))
        })
        .take(5)
        .map(|f| f.name.as_str())
        .collect();
    let mut bad_lines = match diff {
        Ok(d) => lines_matching(d, &rules.hygiene_lines),
        Err(e) if !opts.hygiene_read => {
            return done(
                Kind::Blocked,
                format!("{line} hygiene: diff not readable ({e}) BLOCKED"),
                false,
            );
        }
        Err(_) => 0,
    };
    if bad_lines != 0 && opts.hygiene_read {
        line.push_str(&format!(" hygiene-lines-read:{bad_lines}"));
        bad_lines = 0;
    }
    if !bad_files.is_empty() || bad_lines != 0 {
        let line = format!(
            "{line} hygiene: files [{}] lines-with-local-path {bad_lines} BLOCKED",
            bad_files.join(" ")
        );
        return done(Kind::Blocked, line, false);
    }
    if let Some(why) = need!(f.closing_block, Need::ClosingKeywords) {
        return done(Kind::Blocked, format!("{line} {why} BLOCKED"), false);
    }
    Step::Merge(line)
}

async fn update_files(
    (forge, compared): (&impl Forge, &Compared),
    repo: &str,
    parent: &str,
    main: &str,
) -> Result<(FileList, FileList)> {
    let to_list = |res: Result<Vec<String>>| match res {
        Ok(files) => Ok(FileList { files, whole: true }),
        Err(Error::IncompleteComparison(_)) => Ok(FileList {
            files: Vec::new(),
            whole: false,
        }),
        Err(e) => Err(e),
    };
    let mine = to_list(compared.files(forge, repo, main, parent).await)?;
    let theirs = to_list(compared.files(forge, repo, parent, main).await)?;
    Ok((mine, theirs))
}

/// What `main` gained (`theirs`) that a change (`mine`) must be revalidated for: files both
/// touch and global paths, at most three of each; also when either list is not known whole
/// (the API lists at most 300) or `mine` is empty. `None`: nothing, as when `theirs` is
/// whole and empty: `main` is ahead only by merge commits of what the branch holds (a train
/// car behind the merge of the car it contains, hgl-ai#231).
fn moved_in(mine: &FileList, theirs: &FileList, global_paths: &[String]) -> Option<String> {
    if theirs.whole && theirs.files.is_empty() {
        return None;
    }
    let mut overlap: String = mine
        .files
        .iter()
        .filter(|m| theirs.files.contains(m))
        .take(3)
        .map(|m| format!("{m} "))
        .collect();
    let global: String = theirs
        .files
        .iter()
        .filter(|t| global_paths.iter().any(|g| t.starts_with(g.as_str())))
        .take(3)
        .map(|t| format!("{t} "))
        .collect();
    if mine.files.is_empty() || theirs.files.is_empty() || !mine.whole || !theirs.whole {
        overlap.push_str("(file lists not known whole) ");
    }
    let w = format!("{overlap}{global}");
    (!w.is_empty()).then(|| w.trim_end().to_string())
}

/// A `receipt` note's PROTO-19 body bound to its note as the gate binds receipts.
pub(crate) fn bound_receipt(
    owner: &str,
    note: &hgl_ai_proto::Note,
    to_controller: bool,
) -> Option<ReviewReceipt> {
    state::bound_receipt(owner, note, to_controller)
}

pub(crate) fn independent_clean(r: &SeenReceipt, authors: &[Family]) -> bool {
    !authors.is_empty()
        && r.receipt.reviewer.as_str() == r.sender
        && r.receipt.verdict == Verdict::Clean
        && policy::independent(r.receipt.family, authors)
}

/// Gate receipts arrive sorted by source sequence, with off-main deltas removed.
fn review_evidence(f: &Facts) -> policy::Reviews<'_> {
    let authors = f
        .authors
        .as_ref()
        .and_then(|r| r.as_deref().ok())
        .unwrap_or_default();
    let receipts = f
        .receipts
        .as_ref()
        .and_then(|r| r.as_deref().ok())
        .unwrap_or_default();
    judge_reviews(
        authors,
        &f.author_seats,
        f.verified.as_ref(),
        f.signoff.as_ref(),
        receipts,
    )
}

fn judge_reviews<'a>(
    authors: &[Family],
    author_seats: &BTreeSet<String>,
    verified: Option<&'a policy::VerifiedReviews>,
    signoff: Option<&signoff::Signoff>,
    receipts: &'a [SeenReceipt],
) -> policy::Reviews<'a> {
    let mut reviews = policy::Reviews::for_pull(policy::Rule::for_authors(authors), verified);
    let mut excluded = policy::exclusions(authors);
    if let Some(signoff::Signoff::Architect(signers)) = signoff {
        excluded.extend(signers);
    }
    for (index, r) in receipts.iter().enumerate() {
        let head = r.receipt.head.as_str();
        if r.receipt.reviewer.as_str() == r.sender && hgl_ai_proto::check_head(head).is_ok() {
            reviews.record_receipt(
                head,
                if policy::gpt(authors) {
                    r.source_seq
                } else {
                    index as u64
                },
                index,
                r.receipt.verdict,
                !authors.is_empty()
                    && !author_seats.contains(&r.sender)
                    && policy::independent(r.receipt.family, &excluded),
                (
                    r.receipt.family,
                    &r.receipt.model,
                    &r.sender,
                    r.receipt.review_base.as_deref(),
                ),
            );
        }
    }
    reviews
}

fn carry_verdicts(f: &Facts) -> BTreeMap<&str, Verdict> {
    review_evidence(f).verdicts()
}

/// How a merge-only head carries its prior independent clean receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeCarry {
    /// Ordinary carry on `hgl-ai`.
    Ordinary,
    /// Trial E (`same_patch`) Git proof holds on `main`, no blocking ancestor bot threads,
    /// and landing-tree builds passed.
    SamePatchPassed,
    /// Trial E (`same_patch`) Git proof holds on `main`, no blocking ancestor bot threads,
    /// and landing-tree builds are pending or schedulable.
    SamePatchPending,
    /// Does not carry (proof failed, blocking ancestor bot thread, build failed/not-run/unschedulable, or disabled).
    Ask { blocking_threads: Vec<String> },
}

fn carry_ask() -> MergeCarry {
    MergeCarry::Ask {
        blocking_threads: Vec::new(),
    }
}

/// Whether the current head has an independently reviewed ancestor whose receipt carries.
/// Used by the train before requesting a merge-only review, including while CI
/// is still pending. The landing gate remains authoritative for those checks.
pub(crate) async fn has_carried_receipt<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    ahead: &str,
) -> Result<bool> {
    let rules = s.gate_rules(repo);
    let try_ordinary = repo == RECEIPT_CARRY_REPO;
    let try_same_patch = rules.carry_same_patch && !rules.verdicts.is_empty();
    if !rules.receipt || (!try_ordinary && !try_same_patch) {
        return Ok(false);
    }
    let forge = forge::for_repo(gh, s, repo)?;
    Ok(!matches!(
        merge_carry_status(&forge, s, bus, repo, number, head, ahead, &rules).await?,
        MergeCarry::Ask { .. }
    ))
}

/// Trial E (`same_patch`) status for routing a merge-only `Ready` against `main`.
pub(crate) async fn same_patch_carry_status<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    main: &str,
) -> Result<MergeCarry> {
    let rules = s.gate_rules(repo);
    if !rules.receipt || !rules.carry_same_patch || rules.verdicts.is_empty() {
        return Ok(carry_ask());
    }
    let Some(facts) = prepare_carry_facts(forge, s, bus, repo, number, head, main).await? else {
        return Ok(carry_ask());
    };
    same_patch_carry_status_with_forge(forge, s, bus, repo, number, head, main, &rules, &facts)
        .await
}

#[allow(clippy::too_many_arguments)]
async fn merge_carry_status<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    ahead: &str,
    rules: &GateRules,
) -> Result<MergeCarry> {
    let try_ordinary = repo == RECEIPT_CARRY_REPO;
    let try_same_patch = rules.carry_same_patch && !rules.verdicts.is_empty();
    let Some(facts) = prepare_carry_facts(forge, s, bus, repo, number, head, ahead).await? else {
        return Ok(carry_ask());
    };
    let verdicts = carry_verdicts(&facts);
    if verdicts.get(head) == Some(&Verdict::Findings) {
        return Ok(carry_ask());
    }
    if try_ordinary {
        let auth = crate::builds::remote_fetch_auth(
            s,
            repo,
            forge.git_read_token(),
            &s.receipt_carry_url,
        )?;
        if carry::from_remote_declared_as(
            &s.receipt_carry_url,
            head,
            &[ahead],
            &verdicts,
            auth.git_read(),
            carry::Policy::Review(&rules.global_paths),
            &[],
        )
        .await
        .map_err(Error::Invalid)?
        .is_some()
        {
            return Ok(MergeCarry::Ordinary);
        }
    }
    if !try_same_patch {
        return Ok(carry_ask());
    }
    let main = forge.main_head(repo).await?;
    if ahead != main {
        return Ok(carry_ask());
    }
    same_patch_carry_status_with_forge(forge, s, bus, repo, number, head, &main, rules, &facts)
        .await
}

async fn prepare_carry_facts<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    base: &str,
) -> Result<Option<Facts>> {
    let pr = forge.fetch_pr(repo, number).await?;
    if pr.head != head {
        return Ok(None);
    }
    let branch = pr.branch.clone();
    let carry =
        carry_authors_with_forge(forge, s, bus, repo, number, &branch, Some(pr), base).await?;
    if !carry.signed {
        return Ok(None);
    }
    Ok(Some(Facts {
        authors: Some(Ok(carry.families)),
        receipts: Some(Ok(
            receipts_on_main_with_forge(forge, s, bus, repo, number).await?
        )),
        ..Facts::default()
    }))
}

#[allow(clippy::too_many_arguments)]
async fn same_patch_carry_status_with_forge<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    main: &str,
    rules: &GateRules,
    facts: &Facts,
) -> Result<MergeCarry> {
    let verdicts = carry_verdicts(facts);
    if verdicts.get(head) == Some(&Verdict::Findings)
        || !verdicts.values().any(|v| *v == Verdict::Clean)
    {
        return Ok(carry_ask());
    }
    let url = if repo == RECEIPT_CARRY_REPO {
        s.receipt_carry_url.clone()
    } else {
        s.clone_url_for(repo)
    };
    let proof = async {
        let auth = forge::fetch_auth(forge.git_read_token(), s, repo).map_err(|e| e.to_string())?;
        let dir = crate::land::history::fetch_commits_as(&url, &[head, main], auth.git_read())
            .await
            .map_err(|e| e.to_string())?;
        carry::same_patch(dir.path(), head, main, &rules.global_paths, &verdicts).await
    }
    .await;
    let proof = match proof {
        Ok(Some(proof)) => proof,
        Ok(None) => return Ok(carry_ask()),
        Err(error) => {
            tracing::warn!(repo, number, head, %error, "same-patch carry proof failed; asking review");
            return Ok(carry_ask());
        }
    };
    if !s.review_bot.is_empty() {
        let list = forge.review_threads(repo, number).await?;
        let threads = unresolved_threads(&list, &s.review_bot);
        if proof.ancestors.iter().any(|sha| threads.bot_at(sha) != 0) {
            let commits: Vec<&str> = proof.ancestors.iter().map(String::as_str).collect();
            let blocking_threads =
                bot_thread_links(forge, repo, number, &list, &s.review_bot, &commits, true);
            return Ok(MergeCarry::Ask { blocking_threads });
        }
    }
    let trees = crate::builds::LandingTrees::for_url(s, repo, forge.git_read_token(), url);
    if skip_local_verdicts_with_forge(forge, repo, main, head, &rules.verdicts_skip_paths).await?
        && !release::precedes_exemption(Some(bus), &trees, repo, head, main, None).await
    {
        return Ok(carry_ask());
    }
    let mut states = Vec::with_capacity(rules.verdicts.len());
    for name in &rules.verdicts {
        let st = Box::pin(crate::builds::verdict_state_with(
            Some(bus),
            Requests::Train(None),
            Some(&trees),
            repo,
            number,
            name,
            head,
            main,
        ))
        .await?;
        states.push((name.clone(), st));
    }
    let builds = policy::Builds::judge(&rules.verdicts, &states);
    if builds.failure(false).is_some()
        || !builds.absent.is_empty()
        || states
            .iter()
            .any(|(_, v)| matches!(v, VerdictState::Missing(Some(_))))
    {
        return Ok(carry_ask());
    }
    let missing = states
        .iter()
        .any(|(_, v)| matches!(v, VerdictState::Missing(None)));
    if missing
        && !s.train_allowed(repo)
        && !crate::builds::at_ready::can_schedule(bus, s, repo, number, head).await?
    {
        return Ok(carry_ask());
    }
    if !builds.pending.is_empty() {
        return Ok(MergeCarry::SamePatchPending);
    }
    Ok(if proof.passed(head, main, &states) {
        MergeCarry::SamePatchPassed
    } else {
        carry_ask()
    })
}

/// The families ROLE-11 counts as authors for a carried receipt, as the train reads them: the
/// gate's author set and, when the repository has an owner bar, the architect who signed off.
pub(crate) struct CarryAuthors {
    pub(crate) families: Vec<Family>,
    /// False when the owner bar's sign-off is missing or unverified: the train counts no
    /// carried receipt then.
    pub(crate) signed: bool,
}

/// `pr` is the pull request as read now, when the caller has it; only the owner bar reads it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn carry_authors<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    branch: &str,
    pr: Option<Pr>,
    main: &str,
) -> Result<CarryAuthors> {
    let forge = forge::for_repo(gh, s, repo)?;
    carry_authors_with_forge(&forge, s, bus, repo, number, branch, pr, main).await
}

#[allow(clippy::too_many_arguments)]
async fn carry_authors_with_forge<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    branch: &str,
    pr: Option<Pr>,
    main: &str,
) -> Result<CarryAuthors> {
    let rules = s.gate_rules(repo);
    let mut families = crate::authors::authors(bus, repo, number, branch, None).await?;
    if !rules.owner_bar {
        return Ok(CarryAuthors {
            families,
            signed: true,
        });
    }
    let pr = match pr {
        Some(pr) => pr,
        None => forge.fetch_pr(repo, number).await?,
    };
    let facts = Facts {
        pr,
        main: Some(main.to_owned()),
        ..Facts::default()
    };
    let signoff = signoff::check(forge, s, Some(bus), repo, &facts, &rules).await?;
    let signed = !matches!(
        signoff,
        signoff::Signoff::Missing | signoff::Signoff::Unverified(_)
    );
    if signed {
        signoff.add_families(&mut families);
    }
    Ok(CarryAuthors { families, signed })
}

/// Whether a stack delta review's omitted base is on `main`: it counts only then.
pub(crate) async fn review_base_on_main(
    gh: &impl Gh,
    s: &Settings,
    repo: &str,
    main: &str,
    base: &str,
) -> Result<bool> {
    let forge = forge::for_repo(gh, s, repo)?;
    stack::on_main(&forge, repo, main, base).await
}

/// Whether a review of `from` still reaches `head`: each first-parent step back to `from`
/// is a merge that carries (ROLE-11) of a commit reachable from one of `bases`, and no
/// commit after `from` has findings. It does not judge the receipt at `from`, the
/// sign-off or the checks; the landing gate stays authoritative.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn review_carries_to<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    authors: Vec<Family>,
    from: &str,
    head: &str,
    bases: &[&str],
) -> Result<bool> {
    let forge = forge::for_repo(gh, s, repo)?;
    let facts = Facts {
        authors: Some(Ok(authors)),
        // A clean delta review whose base is off `main` clears no findings, as for the gate.
        receipts: Some(Ok(receipts_on_main_with_forge(
            &forge, s, bus, repo, number,
        )
        .await?)),
        ..Facts::default()
    };
    let mut verdicts = carry_verdicts(&facts);
    if verdicts.get(head) == Some(&Verdict::Findings) {
        return Ok(false);
    }
    // Walk past clean commits between the two; stop at findings, and succeed at `from`.
    verdicts.retain(|_, verdict| *verdict == Verdict::Findings);
    verdicts.insert(from, Verdict::Clean);
    Ok(carry::from_remote(
        &s.receipt_carry_url,
        head,
        bases,
        &verdicts,
        forge.git_read_token(),
        carry::Policy::Review(&s.gate_rules(repo).global_paths),
    )
    .await
    .map_err(Error::Invalid)?
    .is_some())
}

/// Explain the ROLE-11 decision and whether waiting may bring the missing review.
fn explain_receipt<'a>(
    authors: &std::result::Result<Vec<Family>, String>,
    receipts: &'a std::result::Result<Vec<SeenReceipt>, String>,
    head: &str,
    review: policy::Review,
) -> std::result::Result<&'a SeenReceipt, (String, bool)> {
    let authors = match authors {
        Ok(a) if a.is_empty() => {
            return Err((
                "ROLE-11: no author family known (neither the PR author ledger nor an implementor tree records one); a receipt cannot be checked".into(),
                false,
            ));
        }
        Ok(a) => a,
        Err(e) => {
            return Err((
                if e == crate::authors::TASK_UNKNOWN {
                    e.clone()
                } else {
                    format!("ROLE-11: the authors' families not read ({e})")
                },
                false,
            ));
        }
    };
    let receipts = match receipts {
        Ok(r) => r,
        Err(e) => return Err((format!("ROLE-11: receipts not read ({e})"), false)),
    };
    let at_head: Vec<&SeenReceipt> = receipts
        .iter()
        .filter(|r| r.receipt.head == head && r.receipt.reviewer.as_str() == r.sender)
        .collect();
    let names = |fs: &[Family]| fs.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(",");
    if review.verdict() == Some(Verdict::Clean) {
        return Ok(&receipts[review.clean().expect("clean review")]);
    }
    let why = if review.verdict() == Some(Verdict::Findings) {
        "ROLE-11: the receipts at the head have findings".to_string()
    } else if let Some(missing) = review.missing() {
        return Err((format!("ROLE-11: {missing}"), true));
    } else if !at_head.is_empty() {
        format!(
            "ROLE-11: the clean receipts at the head are from the authors' family ({}); another family must review",
            names(authors)
        )
    } else {
        format!(
            "ROLE-11: no clean review receipt at the head from a family other than the authors' ({})",
            names(authors)
        )
    };
    Err((why, at_head.is_empty()))
}

fn bot_author(comment: &ReviewThreadComment, bot_login: &str) -> bool {
    comment.author_is_bot
        && comment
            .author
            .as_deref()
            .is_some_and(|login| crate::bot::is_bot(login, bot_login))
}

/// Unresolved threads from other authors always block. The configured bot's
/// P0/P1 threads block only at the head or on a verified receipt-carry chain.
#[derive(Debug, Clone, Default)]
pub struct BlockingThreads {
    pub(crate) other: u64,
    bot: BTreeMap<String, u64>,
}

impl BlockingThreads {
    pub(crate) fn at_landing(&self, head: &str, carried: &[String]) -> u64 {
        self.other + self.bot_at(head) + carried.iter().map(|sha| self.bot_at(sha)).sum::<u64>()
    }

    pub(crate) fn bot_at(&self, head: &str) -> u64 {
        self.bot
            .get(&head.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }
}

pub(crate) fn unresolved_threads(threads_in: &[ReviewThread], bot_login: &str) -> BlockingThreads {
    let mut threads = BlockingThreads::default();
    for thread in threads_in.iter().filter(|t| !t.resolved) {
        let Some(comment) = &thread.first_comment else {
            threads.other += 1;
            continue;
        };
        if bot_author(comment, bot_login) {
            if let Some(commit) = comment.commit.as_deref()
                && comment.body.lines().next().is_some_and(|title| {
                    title.contains("![P0 Badge](") || title.contains("![P1 Badge](")
                })
            {
                *threads.bot.entry(commit.to_ascii_lowercase()).or_default() += 1;
            }
        } else if !bot_login.is_empty() || !comment.author_is_bot {
            threads.other += 1;
        }
    }
    threads
}

pub(crate) async fn blocking_threads<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    pr: &Pr,
) -> Result<u64> {
    let forge = forge::for_repo(gh, s, repo)?;
    let list = forge.review_threads(repo, pr.number).await?;
    let threads = unresolved_threads(&list, &s.review_bot);
    Ok(threads.other + threads.bot_at(&pr.head))
}

/// Open exact-head bot threads for a reviewer. Links are rebuilt by the adapter
/// from numeric comment IDs so untrusted review text and URLs never enter a routing note.
pub(crate) async fn advisory_bot_threads<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Vec<String>> {
    if s.review_bot.is_empty() {
        return Ok(Vec::new());
    }
    let forge = forge::for_repo(gh, s, repo)?;
    let threads = forge.review_threads(repo, pr).await?;
    Ok(bot_thread_links(
        &forge,
        repo,
        pr,
        &threads,
        &s.review_bot,
        &[head],
        false,
    ))
}

fn bot_thread_links<F: Forge>(
    forge: &F,
    repo: &str,
    pr: u64,
    threads: &[ReviewThread],
    bot_login: &str,
    commits: &[&str],
    p0_p1_only: bool,
) -> Vec<String> {
    let mut links = Vec::new();
    for comment in threads
        .iter()
        .filter(|t| !t.resolved)
        .filter_map(|t| t.first_comment.as_ref())
    {
        let priority_ok = !p0_p1_only
            || comment.body.lines().next().is_some_and(|title| {
                title.contains("![P0 Badge](") || title.contains("![P1 Badge](")
            });
        if bot_author(comment, bot_login)
            && priority_ok
            && comment
                .commit
                .as_deref()
                .is_some_and(|sha| commits.iter().any(|c| sha.eq_ignore_ascii_case(c)))
        {
            let link = comment
                .discussion_url
                .clone()
                .unwrap_or_else(|| forge.pr_files_url(repo, pr));
            if !links.contains(&link) {
                links.push(link);
            }
        }
    }
    links
}

/// The pull request read through `repo`'s configured forge adapter.
pub async fn fetch_pr<G: Gh>(gh: &G, s: &Settings, repo: &str, number: u64) -> Result<Pr> {
    let forge = forge::for_repo(gh, s, repo)?;
    forge.fetch_pr(repo, number).await
}

/// How many times, and how far apart, a merge the forge reported done is looked for on the
/// pull request, which may lag behind.
const READ_BACK: (u32, std::time::Duration) = (5, std::time::Duration::from_secs(2));

/// The pull request after a merge; when the merge was reported done, read again a few
/// times until it shows merged. With the hub, the hold is read right before each read
/// (row 13): [`Error::Held`] once it holds, nothing more read; a hold that cannot be read
/// is a failed read too.
async fn read_back<F: Forge>(
    forge: &F,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    reported: bool,
) -> Result<Pr> {
    let unheld = async || -> Result<()> {
        if let Some(b) = bus
            && let Some(until) = intent::hold_now(b).await?
        {
            return Err(Error::Held {
                until,
                before: "reading the merge back".into(),
            });
        }
        Ok(())
    };
    unheld().await?;
    let mut pr = forge.fetch_pr(repo, number).await;
    let mut left = if reported { READ_BACK.0 } else { 0 };
    while pr.as_ref().is_ok_and(|p| !p.merged) && left > 0 {
        tokio::time::sleep(READ_BACK.1).await;
        unheld().await?;
        pr = forge.fetch_pr(repo, number).await;
        left -= 1;
    }
    pr
}

/// The head of `main` of a repository.
pub async fn main_head<G: Gh>(gh: &G, s: &Settings, repo: &str) -> Result<String> {
    let forge = forge::for_repo(gh, s, repo)?;
    forge.main_head(repo).await
}

/// Notes read per pass over the controller's notes for receipts.
const RECEIPT_WINDOW: usize = 1000;

/// The review receipts for `repo` #`pr` among the controller's notes on the hub (HGL_NOTES
/// keeps 14 days): `receipt` notes whose body holds PROTO-19 JSON for this pull request.
pub async fn receipts(bus: &Bus, s: &Settings, repo: &str, pr: u64) -> Result<Vec<SeenReceipt>> {
    let seats = land_check::Seats::from_hosts(&bus.hosts().await?);
    let owner = s.owner_for(repo);
    let mut out = read_receipts_for_owner(bus, s, owner, |n, r| seats.accepts_review(n, r)).await?;
    out.retain(|r| r.receipt.repo == repo && r.receipt.pr == pr);
    Ok(out)
}

pub(crate) async fn receipts_on_main(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
) -> Result<Vec<SeenReceipt>> {
    let forge = forge::for_repo(gh, s, repo)?;
    receipts_on_main_with_forge(&forge, s, bus, repo, number).await
}

async fn receipts_on_main_with_forge<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
) -> Result<Vec<SeenReceipt>> {
    let receipts = receipts(bus, s, repo, number).await?;
    if !receipts.iter().any(|r| r.receipt.review_base.is_some()) {
        return Ok(receipts);
    }
    let main = forge.main_head(repo).await?;
    stack::eligible_receipts(forge, repo, &main, receipts).await
}

/// The review receipts of every pull request, as [`receipts`] reads them.
pub(crate) async fn all_receipts(bus: &Bus, s: &Settings) -> Result<Vec<SeenReceipt>> {
    let seats = land_check::Seats::from_hosts(&bus.hosts().await?);
    read_receipts(bus, s, |n, r| seats.accepts_review(n, r)).await
}

async fn read_receipts(
    bus: &Bus,
    s: &Settings,
    eligible: impl Fn(&hgl_ai_bus::StreamNote, &ReviewReceipt) -> bool + Send,
) -> Result<Vec<SeenReceipt>> {
    read_receipts_for_owner(bus, s, &s.owner, eligible).await
}

async fn read_receipts_for_owner(
    bus: &Bus,
    s: &Settings,
    owner: &str,
    eligible: impl Fn(&hgl_ai_bus::StreamNote, &ReviewReceipt) -> bool + Send,
) -> Result<Vec<SeenReceipt>> {
    let mut out: Vec<SeenReceipt> = Vec::new();
    let mut sources = BTreeSet::new();
    let mut from = 1;
    let seats = s.review_inboxes();
    loop {
        let (got, last) = bus.read_page(&seats, from, RECEIPT_WINDOW).await?;
        // Page by delivery sequence, but judge reviews by source sequence.
        let Some(last) = last else {
            out.sort_by_key(|seen| seen.source_seq);
            return Ok(out);
        };
        from = last + 1;
        for sn in got {
            let receipt = state::bound_receipt(owner, &sn.note, sn.note.recipient == s.controller);
            // The first bound original delivery of a review claims its source,
            // eligible or not: a later copy never replaces a refused original,
            // and a routing copy is never a receipt (hgl-ai#2588). We read
            // both review inboxes, so every original is read. `land check`'s
            // fold claims the same way.
            let claimed = receipt.as_ref().is_some_and(|r| {
                r.kind == ReceiptKind::Review
                    && (state::forwarded_from(sn.msg_id.as_deref()).is_some()
                        || !sources.insert(sn.seq))
            });
            if let Some(r) = receipt.filter(|r| eligible(&sn, r)) {
                let seq = if r.kind == ReceiptKind::Review {
                    state::review_sequence(sn.seq, sn.msg_id.as_deref())
                } else {
                    sn.seq
                };
                let seen = SeenReceipt {
                    source_seq: seq,
                    sender: sn.note.sender.to_string(),
                    receipt: r,
                };
                // A genuine reissue can supersede a finding. A delayed copy
                // must neither supersede it nor roll back a newer reissue.
                if seen.receipt.kind == ReceiptKind::Review {
                    if !claimed {
                        out.push(seen);
                    }
                } else if let Some(prior) = out
                    .iter_mut()
                    .find(|prior| prior.sender == seen.sender && prior.receipt == seen.receipt)
                {
                    // Repeating an identical architect sign-off must not
                    // move the start of its reviewer-family exclusion.
                    prior.source_seq = prior.source_seq.min(seq);
                } else {
                    out.push(seen);
                }
            }
        }
    }
}

const NO_HUB: &str = "no hub connection";

#[allow(clippy::too_many_arguments)]
async fn fill<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    f: &mut Facts,
    rules: &mut GateRules,
    need: Need,
    closes: Option<u64>,
    requests: Requests<'_>,
    projected_url: Option<&str>,
) -> Result<()> {
    let n = f.pr.number;
    let head = f.pr.head.clone();
    let main = f.main.as_deref().unwrap_or_default();
    match need {
        Need::Main => f.main = Some(forge.main_head(repo).await?),
        Need::Tier => {
            f.tier =
                Some(tier::for_landing_with_forge(forge, s, repo, &f.pr, main, bus, closes).await?)
        }
        Need::Unresolved => {
            let list = forge.review_threads(repo, n).await?;
            f.threads = Some(unresolved_threads(&list, &s.review_bot));
        }
        Need::Behind => {
            f.behind = Some(forge.commits_behind(repo, &head, main).await?);
        }
        Need::Predecessor => {
            let preference = match bus {
                Some(bus) => order::Preference::for_gate(bus, repo, s.train_allowed(repo)).await?,
                None => order::Preference::default(),
            };
            f.predecessor = Some(
                stack::predecessor(
                    forge,
                    repo,
                    n,
                    &head,
                    main,
                    f.verdict_base.as_deref(),
                    &preference,
                )
                .await?,
            );
        }
        Need::Parents => {
            f.parents = Some(forge.commit_parents(repo, &head).await?);
        }
        Need::Verdicts => {
            // A stacked head includes the changes of the car ahead. Compare only
            // what this car contributes to the base its builder would use.
            let base = f.verdict_base.as_deref().unwrap_or(main);
            let trees = crate::builds::LandingTrees::for_repo_or_local(
                s,
                repo,
                forge.git_read_token(),
                projected_url,
            );
            if f.verdicts.is_none()
                && if let Some(url) = projected_url {
                    crate::land::history::skips_paths(url, base, &head, &rules.verdicts_skip_paths)
                        .await?
                } else if base == main && !rules.verdicts_skip_paths.is_empty() {
                    let paths = Box::pin(comparison(forge, repo, main, &head)).await?;
                    let skip = every_path_matches(&paths, &rules.verdicts_skip_paths);
                    f.comparison = Some(paths);
                    skip
                } else {
                    Box::pin(skip_local_verdicts_with_forge(
                        forge,
                        repo,
                        base,
                        &head,
                        &rules.verdicts_skip_paths,
                    ))
                    .await?
                }
                // A release cut is gated on the nightly's steps whatever the exemption.
                && !release::precedes_exemption(bus, &trees, repo, &head, base, None).await
            {
                rules.verdicts_skipped = true;
                rules.verdicts.clear();
            }
            let mut out = Vec::new();
            for name in &rules.verdicts {
                // Keep the two-bucket verdict read off the merge train's call stack.
                let st = Box::pin(crate::builds::verdict_state_checked(
                    bus,
                    requests,
                    Some(&trees),
                    Some(forge),
                    repo,
                    n,
                    name,
                    &head,
                    base,
                ))
                .await?;
                out.push((name.clone(), st));
            }
            f.verdicts = Some(out);
        }
        Need::Checks => {
            f.checks = Some(forge.commit_checks(repo, &head).await?);
        }
        Need::CompareFiles => {
            let (mine, theirs) =
                update_files((forge, &Compared::default()), repo, &head, main).await?;
            f.mine = Some(mine);
            f.theirs = Some(theirs);
        }
        Need::Comparison => {
            f.comparison = Some(Box::pin(comparison(forge, repo, main, &head)).await?);
        }
        Need::PrFiles => {
            f.pr_files = Some(forge.pr_files(repo, n).await?);
        }
        Need::Diff => {
            let d = forge.pr_diff(repo, n).await;
            // A read the guard stopped is no answer of the forge's: not a diff that cannot be
            // read (r5's finding 12 on #257).
            match d {
                Err(e) if crate::guard::not_github(&e) => return Err(e),
                d => f.diff = Some(d.map_err(|e| e.to_string())),
            }
        }
        Need::UpdateFiles => {
            let parent = f
                .parents
                .as_ref()
                .and_then(|p| p.first())
                .cloned()
                .ok_or_else(|| resp("git/commits", "no parent"))?;
            f.update_files =
                Some(update_files((forge, &Compared::default()), repo, &parent, main).await?);
        }
        Need::Receipts => {
            f.declared = generated::declared(bus, repo).await;
            f.receipts = Some(match bus {
                Some(b) => {
                    let eligible =
                        stack::eligible_receipts(forge, repo, main, receipts(b, s, repo, n).await?)
                            .await?;
                    if matches!(&f.authors, Some(Ok(authors)) if policy::gpt(authors)) {
                        f.verified = Box::pin(policy::VerifiedReviews::read(
                            b,
                            s,
                            repo,
                            n,
                            (&head, main),
                            clean_at_head(&eligible, &head),
                        ))
                        .await?;
                    }
                    Ok(eligible)
                }
                None => Err(NO_HUB.into()),
            });
        }
        Need::Signoff => {
            f.signoff = Some(Box::pin(signoff::check(forge, s, bus, repo, f, rules)).await?);
        }
        Need::SignoffFiles => {
            // An unread list is kept as its reason: the sign-off is then needed.
            f.signoff_files = Some(
                Box::pin(signoff::files(forge, s, repo, main, &head))
                    .await
                    .map_err(|e| {
                        crate::precheck::redact(&e.to_string())
                            .chars()
                            .take(200)
                            .collect()
                    }),
            );
        }
        Need::OwnerQuestion => {
            f.owner_question = Some(
                Box::pin(owner_questions::check(
                    forge,
                    s,
                    bus,
                    repo,
                    &f.pr,
                    &rules.owner_question_labels,
                    closes,
                ))
                .await?,
            );
        }
        Need::Authors => {
            f.authors = Some(match bus {
                Some(b) => {
                    match crate::authors::bound(b, repo, f.pr.number, &f.pr.branch, closes).await {
                        Ok(bound) => {
                            f.author_seats = bound.seats;
                            Ok(bound.families)
                        }
                        Err(Error::Invalid(error)) if error == crate::authors::TASK_UNKNOWN => {
                            Err(error)
                        }
                        Err(error) => return Err(error),
                    }
                }
                None => Err(NO_HUB.into()),
            });
        }
        Need::ReceiptCarry => {
            let main = f
                .main
                .as_deref()
                .ok_or_else(|| resp("receipt carry", "no main"))?;
            let from = if repo == RECEIPT_CARRY_REPO {
                carry::from_remote(
                    &s.receipt_carry_url,
                    &head,
                    &[main],
                    &carry_verdicts(f),
                    forge.git_read_token(),
                    carry::Policy::Review(&rules.global_paths),
                )
                .await
            } else {
                let parent = f
                    .parents
                    .as_ref()
                    .and_then(|parents| parents.first())
                    .ok_or_else(|| resp("git/commits", "no parent"))?;
                Ok(
                    Box::pin(matches_branch_update(forge, s, repo, parent, main, &head))
                        .await?
                        .then(|| vec![parent.clone()]),
                )
            };
            f.receipt_carry = Some(from);
        }
        Need::SamePatch => {
            let url = if repo == RECEIPT_CARRY_REPO {
                s.receipt_carry_url.clone()
            } else {
                s.clone_url_for(repo)
            };
            let read = async {
                let auth = forge::fetch_auth(forge.git_read_token(), s, repo)
                    .map_err(|e| e.to_string())?;
                let dir =
                    crate::land::history::fetch_commits_as(&url, &[&head, main], auth.git_read())
                        .await
                        .map_err(|e| e.to_string())?;
                carry::same_patch(
                    dir.path(),
                    &head,
                    main,
                    &rules.global_paths,
                    &carry_verdicts(f),
                )
                .await
            };
            f.same_patch = Some(Box::pin(read).await);
        }
        Need::GeneratedCarry => {
            let main = f
                .main
                .as_deref()
                .ok_or_else(|| resp("receipt carry", "no main"))?;
            let paths = generated::paths(&f.declared);
            let url = if repo == RECEIPT_CARRY_REPO {
                s.receipt_carry_url.clone()
            } else {
                s.clone_url_for(repo)
            };
            let chain =
                match crate::builds::remote_fetch_auth(s, repo, forge.git_read_token(), &url) {
                    Ok(auth) => carry::from_remote_declared_as(
                        &url,
                        &head,
                        &[main],
                        &carry_verdicts(f),
                        auth.git_read(),
                        carry::Policy::Review(&rules.global_paths),
                        &paths,
                    )
                    .await
                    .map(|chain| chain.and_then(|c| c.generated(&f.declared))),
                    Err(e) => Err(e.to_string()),
                };
            f.generated_carry = Some(chain);
        }
        Need::GeneratedProof => {
            let Some(Ok(Some(g))) = &f.generated_carry else {
                return Err(resp("generated carry", "no chain"));
            };
            let base = f.verdict_base.as_deref().unwrap_or(main);
            let trees = crate::builds::LandingTrees::for_repo_or_local(
                s,
                repo,
                forge.git_read_token(),
                projected_url,
            );
            f.generated_proof = Some(
                Box::pin(generated::verify(
                    g,
                    &trees,
                    bus,
                    repo,
                    &head,
                    base,
                    f.verdicts.as_deref().unwrap_or_default(),
                ))
                .await?,
            );
        }
        Need::ClosingKeywords => {
            let (declared, block) = Box::pin(closing_block_for_pr(
                forge,
                s,
                bus,
                repo,
                &f.pr,
                f.main.as_deref(),
                closes,
            ))
            .await?;
            f.declared_closing = Some(declared);
            f.closing_block = Some(block);
        }
    }
    Ok(())
}

async fn closing_block_for_pr<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: &Pr,
    main: Option<&str>,
    closes: Option<u64>,
) -> Result<(Box<[IssueRef]>, Option<Box<str>>)> {
    let independent = independent_closing_tasks(s, bus, repo, pr, closes).await?;
    let full = s.full(repo);
    // Keep body-derived declarations gate-local so each confirmed read at landing recomputes them.
    let mut declared = independent.clone();
    declared.extend(crate::forge::closing::parse_closes_task_fields(
        &full, &pr.body,
    ));
    let main = match main {
        Some(m) => m.to_owned(),
        None => forge.main_head(repo).await?,
    };
    let commits = forge
        .landing_commit_messages(repo, &main, &pr.head)
        .await?
        .unwrap_or_default();
    let block = crate::forge::closing::check_landing_closing_keywords(
        &full,
        &pr.body,
        Some(&pr.title),
        &commits,
        &declared,
    )
    .map(String::into_boxed_str);
    Ok((independent.into_boxed_slice(), block))
}

async fn independent_closing_tasks(
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: &Pr,
    closes: Option<u64>,
) -> Result<Vec<IssueRef>> {
    let full = s.full(repo);
    let mut declared = Vec::new();
    if let Some(n) = closes {
        declared.push(IssueRef::new(&full, n));
    }
    if let Some(task) = crate::forge::closing::branch_task_issue(
        &full,
        &pr.branch,
        &s.branch_prefix,
        pr.head_repo.as_deref(),
    ) {
        declared.push(task);
    }
    if pr.head_is_on(&full)
        && let Some(b) = bus
    {
        let ledger = crate::authors::read(b, repo, pr.number).await?;
        declared.extend(ledger.tasks.into_iter().map(|n| IssueRef::new(&full, n)));
        let trees = b.trees().await?;
        for tree in state::registered_pr_tasks(&trees, repo, &pr.branch, pr.number) {
            declared.push(IssueRef::new(&full, tree.task.issue));
        }
    }
    Ok(declared)
}

/// Confirm the tier and its comparison base before a forge write.
async fn recheck_tier<F: Forge>(
    forge: &F,
    s: &Settings,
    repo: &str,
    f: &Facts,
    bus: Option<&Bus>,
    closes: Option<u64>,
) -> Result<Option<Outcome>> {
    let (Some(tier), Some(main)) = (f.tier, f.main.as_deref()) else {
        return Ok(None);
    };
    let current = tier::for_landing_with_forge(forge, s, repo, &f.pr, main, bus, closes).await?;
    if current == tier
        && forge
            .main_head(repo)
            .await
            .map_err(tier::landing_read_error)?
            == main
    {
        return Ok(None);
    }
    let moved = current == LandingTier::Moved || current == tier;
    let (kind, why) = if moved {
        (
            Kind::Wait,
            "pull request or main moved after the gate read WAIT",
        )
    } else {
        (
            Kind::Blocked,
            "tier label or minimum changed after the gate read BLOCKED",
        )
    };
    Ok(Some(Outcome::new(
        kind,
        format!("{repo} #{}: {why}", f.pr.number),
        moved,
        &f.pr.head,
    )))
}

/// Run the gate on `repo#number` for the head `asked`, deciding on `pr`: the pull request
/// read the landing's verdict was MERGE on ([`landing::assess`]), not a read of its own, so
/// a merge between two reads never reaches the gate. With `act`, bring the branch up to
/// date or merge where the gate says so, and ask `builds` for the local build verdicts it
/// lacks; without, say what it would do. Under a landing lock, the lock is confirmed ours
/// right before the merge and again after the read back ([`LandLock::confirm`]).
#[allow(clippy::too_many_arguments)]
pub async fn evaluate<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
    pr: Pr,
    opts: &Opts,
    act: bool,
    lock: Option<&LandLock>,
    builds: Option<&GateBuilds>,
) -> Result<Outcome> {
    let forge = forge::for_repo(gh, s, repo)?.with_hub(bus);
    evaluate_with_forge(
        &forge, s, bus, repo, number, asked, pr, opts, act, lock, builds,
    )
    .await
}

/// Run the gate over any [`Forge`] implementation (FORGE-2).
#[allow(clippy::too_many_arguments)]
pub async fn evaluate_with_forge<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
    pr: Pr,
    opts: &Opts,
    act: bool,
    lock: Option<&LandLock>,
    builds: Option<&GateBuilds>,
) -> Result<Outcome> {
    let result = async {
        if let Some(pin) = opts.pinned_main
            && pr.head != asked
        {
            let main =
                std::str::from_utf8(&pin).map_err(|_| crate::invalid("invalid pinned main"))?;
            if !Box::pin(matches_branch_update(forge, s, repo, asked, main, &pr.head)).await? {
                return Ok(Outcome::new(
                    Kind::Blocked,
                    "helper target changed after dispatch BLOCKED".into(),
                    false,
                    asked,
                ));
            }
        }
        Box::pin(evaluate_with(
            forge,
            s,
            bus,
            repo,
            number,
            asked,
            pr,
            opts,
            act,
            lock,
            builds,
            (),
        ))
        .await
    }
    .await;
    if let Err(Error::Unsupported(ref op)) = result
        && let Some(b) = bus
    {
        alert_unsupported_once(s, b, repo, number, asked, op).await;
    }
    result
}

/// Emit one deduplicated controller alert when a provider cannot satisfy a required
/// operation (FORGE-2). Best-effort: bus errors are logged and never mask the refusal.
pub(crate) async fn alert_unsupported_once(
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    op: &str,
) {
    let op_clean = hgl_ai_proto::redact::single_line(op.trim(), 120);
    let op_id: String = op_clean
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let repo_key = s.repo_name(repo);
    let head_key = head.to_ascii_lowercase();
    let id = format!("forge-unsupported/{repo_key}/{number}/{head_key}/{op_id}");
    match bus.retained_note(Some(&s.controller), 1, &id).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("checking retained alert: {e}");
            return;
        }
    }
    let mut note = hgl_ai_proto::Note::new(
        s.controller.clone(),
        s.controller.clone(),
        hgl_ai_proto::Kind::Note,
        format!(
            "[{}] Alert: forge cannot satisfy {op_clean} for {repo_key}#{number} at {}; landing stopped.",
            s.controller_runtime,
            short(head),
        ),
    );
    note.repo = Some(repo_key);
    note.issue = number;
    note.head = Some(head.to_owned());
    if let Err(e) = bus.send_with_id(&note, &id).await {
        tracing::warn!("sending alert: {e}");
    }
}

/// Train-specific rechecks and recording stay with the train. An ordinary
/// landing uses actual main and has no projected prefix to validate.
pub(crate) trait Position: Copy + Send + Sync {
    fn base(&self) -> Option<&str> {
        None
    }
    fn projected_url(&self) -> Option<&str> {
        None
    }
    fn conflicts(
        self,
        _token: Option<&str>,
        _head: &str,
    ) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }
    fn still_current(
        self,
        _forge: &impl Forge,
        _repo: &str,
        _main: &str,
    ) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(true) }
    }
    fn record_prefix(
        self,
        _bus: &Bus,
        _repo: &str,
        _lock: &LandLock,
        _pr: u64,
        _outcome: &Outcome,
        _branch: &str,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

impl Position for () {}

/// Evaluate a train car or candidate without changing the forge. Reviews and checks
/// use the pull request and the forge's main. Local builds use the proposed main.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_train<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    asked: &str,
    pr: Pr,
    position: impl Position,
    builds: Option<(&GateBuilds, &LandLock)>,
) -> Result<Outcome> {
    hgl_ai_proto::check_head(
        position
            .base()
            .ok_or_else(|| crate::invalid("missing proposed base"))?,
    )?;
    let forge = forge::for_repo(gh, s, repo)?.with_hub(Some(bus));
    let opts = Opts {
        train: true,
        ..Opts::default()
    };
    Box::pin(evaluate_with(
        &forge,
        s,
        Some(bus),
        repo,
        number,
        asked,
        pr,
        &opts,
        false,
        builds.map(|(_, lock)| lock),
        builds.map(|(builds, _)| builds),
        position,
    ))
    .await
}

/// The update-branch response has no new SHA. Verify the observed commit against
/// both dispatched parents and Git's clean merge tree before accepting it on retry.
async fn matches_branch_update<F: Forge>(
    forge: &F,
    s: &Settings,
    repo: &str,
    asked: &str,
    main: &str,
    observed: &str,
) -> Result<bool> {
    for sha in [asked, main, observed] {
        hgl_ai_proto::check_head(sha)
            .map_err(|_| crate::invalid("invalid branch update target"))?;
    }
    let Some(commit) = forge.commit_meta(repo, observed).await? else {
        return Err(Error::BoundedReadNotFound);
    };
    matches_update(
        &commit,
        asked,
        main,
        observed,
        crate::land::history::predict_with_token(
            &s.clone_url_for(repo),
            asked,
            main,
            forge.git_read_token(),
        ),
    )
    .await
}

/// The same exact parents and automatic tree are required for a forge update
/// and for a merge observed in the scratch repository of `land check`.
async fn matches_update(
    commit: &forge::CommitMeta,
    asked: &str,
    main: &str,
    observed: &str,
    prediction: impl Future<Output = Result<crate::land::history::Prediction>>,
) -> Result<bool> {
    if commit.sha != observed
        || commit.parents.len() != 2
        || !commit
            .parents
            .iter()
            .all(|p| hgl_ai_proto::check_head(p).is_ok())
        || commit.parents[0] != asked
        || commit.parents[1] != main
    {
        return Ok(false);
    }
    let expected = prediction.await?;
    Ok(
        matches!(expected, crate::land::history::Prediction::Clean(tree) if commit.tree.as_deref() == Some(tree.as_str())),
    )
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_with<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
    pr: Pr,
    opts: &Opts,
    act: bool,
    lock: Option<&LandLock>,
    builds: Option<&GateBuilds>,
    position: impl Position,
) -> Result<Outcome> {
    hgl_ai_proto::check_head(asked)?;
    // Each front handoff starts a fresh landing helper. Share the train's durable
    // build request so retries wait for the same job even before the builder starts.
    let mut train_builds = builds
        .zip(lock)
        .filter(|_| position.base().is_some() || (act && opts.by == Lander::Coordinator));
    let requests = if opts.train || train_builds.is_some() {
        Requests::Train(None)
    } else {
        Requests::Landing(builds.filter(|_| act))
    };
    let mut rules = s.gate_rules(repo);
    let mut f = Facts {
        pr,
        verdict_base: position.base().map(str::to_owned),
        ..Facts::default()
    };
    let repo = tier::landing_repo(repo)?;
    loop {
        if let Some(main) = opts.pinned_main
            && f.main.as_ref().is_some_and(|m| m.as_bytes() != main)
        {
            return Ok(Outcome::new(
                Kind::Blocked,
                "helper target changed after dispatch BLOCKED".into(),
                false,
                asked,
            ));
        }
        match decide(&f, repo, asked, &rules, opts) {
            step @ (Step::Need(n) | Step::NeedApproved(n)) => {
                if opts.pinned_main.is_some() && n == Need::Verdicts {
                    eprintln!("landing helper checking or requesting build verdicts");
                }
                let read = Box::pin(fill(
                    forge,
                    s,
                    bus,
                    repo,
                    &mut f,
                    &mut rules,
                    n,
                    opts.closes,
                    requests,
                    position.projected_url(),
                ));
                match crate::land::report_wait(read, opts.pinned_main.is_some(), n).await {
                    Err(Error::Held { until, .. }) if matches!(step, Step::NeedApproved(_)) => {
                        return Ok(intent::held(repo, number, &f.pr.head, &until).approve());
                    }
                    other => other?,
                }
                if n == Need::Verdicts
                    && position.base().is_some()
                    && f.verdicts
                        .iter()
                        .flatten()
                        .any(|(_, v)| matches!(v, VerdictState::NotRun(_)))
                {
                    // A checkout can fail because the pair conflicts. Verify it in
                    // Git so a recorded refusal cannot displace merge-only sendback.
                    f.train_conflict = position
                        .conflicts(forge.git_read_token(), &f.pr.head)
                        .await?;
                }
            }
            Step::Done(ref o) if o.waiting_for_verdict && train_builds.is_some() => {
                // A train requests builds only after review approval. Its initial
                // read still catches failed builds even while review is pending.
                if position
                    .conflicts(forge.git_read_token(), &f.pr.head)
                    .await?
                {
                    f.train_conflict = true;
                    continue;
                }
                let prefix_current = position
                    .still_current(forge, repo, f.main.as_deref().unwrap_or_default())
                    .await?;
                let latest = forge.fetch_pr(repo, number).await?;
                if latest.head != f.pr.head
                    || latest.state != "open"
                    || latest.draft
                    || latest.merged
                    || !latest.head_is_on(&s.full(repo))
                    || latest.base != f.pr.base
                    || !prefix_current
                    || f.main.as_deref() != Some(forge.main_head(repo).await?.as_str())
                {
                    return Ok(Outcome::new(
                        Kind::Wait,
                        format!("{repo} #{number} changed before build request WAIT"),
                        true,
                        &f.pr.head,
                    ));
                }
                if let (Some(bus), Some(lock)) = (bus, lock) {
                    if crate::guard::hold_now(bus).await?.is_some() {
                        return Err(Error::Locked(
                            "train deferred while GitHub is on hold".into(),
                        ));
                    }
                    lock.confirm("train build request").await?;
                    position
                        .record_prefix(bus, repo, lock, number, o, &latest.branch)
                        .await?;
                }
                fill(
                    forge,
                    s,
                    bus,
                    repo,
                    &mut f,
                    &mut rules,
                    Need::Verdicts,
                    opts.closes,
                    Requests::Train(train_builds.take()),
                    position.projected_url(),
                )
                .await?;
            }
            Step::Done(mut o) => {
                if !act && builds.is_none() && o.waiting_for_verdict {
                    o.missing_platforms = f
                        .verdicts
                        .iter()
                        .flatten()
                        .filter_map(|(name, state)| {
                            if matches!(state, VerdictState::Missing(_)) {
                                hgl_ai_proto::build::verdict_platform(name)
                            } else {
                                None
                            }
                        })
                        .collect();
                    let missing = o
                        .missing_platforms
                        .iter()
                        .map(|platform| {
                            format!("would request a build of {} on {platform}", f.pr.head)
                        })
                        .collect::<Vec<_>>();
                    if !missing.is_empty() {
                        o.line = format!(
                            "{} [{}] WAIT",
                            o.line.trim_end_matches(" WAIT"),
                            missing.join("; ")
                        );
                    }
                }
                return Ok(o);
            }
            Step::Update(line) if !act => {
                return Ok(Outcome::new(
                    Kind::WouldUpdate,
                    format!("{line} WOULD-UPDATE"),
                    true,
                    &f.pr.head,
                )
                .approve());
            }
            Step::Update(line) => {
                if let Some(outcome) = recheck_tier(forge, s, repo, &f, bus, opts.closes).await? {
                    return Ok(outcome);
                }
                let g = Guard::new(bus, lock.map(|l| l as _));
                let res = match g
                    .check(&format!("updating branch for {repo}#{number}"))
                    .await
                {
                    Ok(()) => forge.update_branch(repo, number, &f.pr.head).await,
                    Err(e) => Err(e),
                };
                return Ok(match res {
                    Ok(()) => {
                        Outcome::new(Kind::Updated, format!("{line} UPDATED"), true, &f.pr.head)
                    }
                    Err(Error::Held { until, .. }) => {
                        intent::held(repo, number, &f.pr.head, &until)
                    }
                    Err(e @ (Error::LeaseLost(_) | Error::Unsupported(_))) => return Err(e),
                    Err(e) => Outcome::new(
                        Kind::Blocked,
                        format!("{line} update failed ({e}) BLOCKED"),
                        false,
                        &f.pr.head,
                    ),
                }
                .approve());
            }
            Step::Merge(mut line) => {
                let advisory = advisory_report(&f, &rules, forge, repo);
                if let Some(report) = &advisory {
                    line.push(' ');
                    line.push_str(report);
                }
                if !act {
                    return Ok(Outcome::new(
                        Kind::WouldMerge,
                        format!("{line} WOULD-MERGE"),
                        false,
                        &f.pr.head,
                    )
                    .approve());
                }
                if let Some(outcome) = recheck_tier(forge, s, repo, &f, bus, opts.closes).await? {
                    return Ok(outcome);
                }
                if f.signoff == Some(signoff::Signoff::Owner)
                    && !merge::owner_signoff(
                        forge,
                        &LandingTarget::new(s, repo, number, &f.pr.head)?,
                    )
                    .await?
                {
                    return Ok(Outcome::new(
                        Kind::Blocked,
                        format!("{line} owner approval changed BLOCKED"),
                        true,
                        &f.pr.head,
                    ));
                }
                if rules.owner_bar
                    && let Some(question) = Box::pin(owner_questions::check(
                        forge,
                        s,
                        bus,
                        repo,
                        &f.pr,
                        &rules.owner_question_labels,
                        opts.closes,
                    ))
                    .await?
                {
                    return Ok(Outcome::new(
                        Kind::Blocked,
                        format!("{line} {} BLOCKED", question.reason()),
                        true,
                        &f.pr.head,
                    ));
                }
                let same_patch = f
                    .same_patch
                    .as_ref()
                    .and_then(|p| p.as_ref().ok())
                    .and_then(Option::as_ref)
                    .is_some();
                let carried = selected_carried_ancestors(&f);
                // Every outcome of the merge step is the approved gate's.
                let merging = Box::pin(merge_step(
                    forge,
                    s,
                    bus,
                    repo,
                    number,
                    &f.pr,
                    f.main.as_deref().expect("the gate read main"),
                    &line,
                    advisory.as_deref(),
                    same_patch,
                    carried,
                    opts,
                    lock,
                    f.declared_closing.as_deref().unwrap_or(&[]),
                    DispatchReview {
                        settings: s,
                        facts: &f,
                        closes: opts.closes,
                    },
                ));
                let r = crate::land::report_wait(
                    merging,
                    opts.pinned_main.is_some(),
                    "forge merge confirmation",
                )
                .await;
                // Approved only about the head that passed: a verdict on another (a record
                // replaced during the merge, r5's finding 2 on #252) is not.
                return r.map(|o| {
                    let same = o.head() == f.pr.head;
                    o.approved_as(same)
                });
            }
        }
    }
}

fn selected_carried_ancestors(f: &Facts) -> &[String] {
    if let Some(Ok(Some(proof))) = &f.same_patch {
        return proof.ancestors.as_slice();
    }
    if matches!(f.generated_proof, Some(generated::Proof::Passed(_)))
        && let Some(Ok(Some(g))) = &f.generated_carry
    {
        return g.ancestors.as_slice();
    }
    if let Some(Ok(Some(ancestors))) = &f.receipt_carry {
        return ancestors.as_slice();
    }
    &[]
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static STALL_SENT: std::sync::Arc<tokio::sync::Notify>;
}

tokio::task_local! {
    // Only while the helper waits on the fenced write for a synchronous merge.
    static RECORDING_MERGE: std::cell::Cell<Option<ReportedMerge>>;
}

/// Evidence a helper stop must preserve even if it beats the gate's own timer.
pub struct ReportedMerge {
    repo: String,
    number: u64,
    head: String,
    left: String,
}

impl ReportedMerge {
    pub fn interrupted(self, reason: &str) -> Result<Outcome> {
        let error = Error::LandingStopped(format!(
            "{reason} while recording the sent intent for {}",
            self.head
        ));
        Outcome::partial(&self.repo, self.number, &self.head, None, &self.left, error)
            .map(Outcome::approve)
    }
}

/// Stop the delegated operation immediately. Keep evidence of a synchronous
/// merge if the signal or helper deadline beats the gate's own timer.
pub async fn interruptible<T, S>(
    work: impl Future<Output = T>,
    stop: impl Future<Output = S>,
) -> std::result::Result<T, (S, Option<ReportedMerge>)> {
    RECORDING_MERGE
        .scope(std::cell::Cell::new(None), async {
            tokio::select! {
                biased;
                why = stop => Err((why, RECORDING_MERGE.with(std::cell::Cell::take))),
                result = work => Ok(result),
            }
        })
        .await
}

/// Bind the fresh ROLE-11 decision to the last forge dispatch check.
pub(crate) struct DispatchReview<'a> {
    pub settings: &'a Settings,
    pub facts: &'a Facts,
    pub closes: Option<u64>,
}

impl DispatchReview<'_> {
    /// Path skips depend only on this exact pair.
    pub async fn review_requirements(
        &self,
        forge: &impl Forge,
        bus: &Bus,
        repo: &str,
        main: &str,
        revision: Option<u64>,
    ) -> Result<Vec<String>> {
        let pr = &self.facts.pr;
        let rules = self.settings.gate_rules(repo);
        let mut skip = Box::pin(skip_local_verdicts_with_forge(
            forge,
            repo,
            main,
            &pr.head,
            &rules.verdicts_skip_paths,
        ))
        .await?;
        // As the gate: a release cut is gated on the nightly's steps whatever the exemption.
        if skip {
            let trees =
                crate::builds::LandingTrees::for_repo(self.settings, repo, forge.git_read_token());
            skip = !release::precedes_exemption(Some(bus), &trees, repo, &pr.head, main, revision)
                .await;
        }
        Ok(if skip { Vec::new() } else { rules.verdicts })
    }

    pub async fn review_threads(&self, forge: &impl Forge, repo: &str) -> Result<()> {
        let pr = &self.facts.pr;
        let list = Box::pin(forge.review_threads(repo, pr.number)).await?;
        let threads = unresolved_threads(&list, &self.settings.review_bot);
        if threads.at_landing(&pr.head, selected_carried_ancestors(self.facts)) != 0 {
            return Err(Error::LandingStopped(
                "unresolved review at review dispatch".into(),
            ));
        }
        Ok(())
    }

    /// Reuse read-only landing verdicts, including handoffs and same-tree
    /// proof. The caller fences the verified receipt set with the Notes window.
    pub async fn review_passes(
        &self,
        forge: &impl Forge,
        bus: &Bus,
        repo: &str,
        main: &str,
        required: &[String],
        revision: Option<u64>,
    ) -> Result<Vec<crate::builds::DispatchPass>> {
        let pr = &self.facts.pr;
        let trees =
            crate::builds::LandingTrees::for_repo(self.settings, repo, forge.git_read_token());
        // The cut is marked in `trees` before any pass is chosen, so that the choice is the
        // gate's: a release cut reuses only a pass with the release scope.
        let cut = if required.is_empty() {
            release::Cut::No
        } else {
            release::cut_of(bus, &trees, repo, &pr.head, main, revision).await?
        };
        if let release::Cut::Unknown(why) = &cut {
            return Err(Error::LandingStopped(format!(
                "release status unknown at review dispatch: {why}"
            )));
        }
        let mut passes = Vec::new();
        for name in required {
            let pass = Box::pin(crate::builds::dispatch_pass(
                bus,
                &trees,
                repo,
                pr.number,
                name,
                (&pr.head, main),
                revision.ok_or_else(|| Error::LandingStopped("missing build recipe".into()))?,
            ))
            .await?;
            if cut == release::Cut::Yes
                && !hgl_ai_proto::build::VerdictValue::parse(&pass.raw).is_some_and(|v| v.release)
            {
                return Err(Error::LandingStopped(format!(
                    "{name} pass lacks the release scope at review dispatch"
                )));
            }
            if self.facts.verdicts.as_ref().is_some_and(|states| {
                !states.iter().any(|(n, state)| {
                    n == name && matches!(state,VerdictState::Pass(raw) if raw == &pass.raw)
                })
            }) {
                return Err(Error::LandingStopped(format!(
                    "{name} pass changed since gate"
                )));
            }
            passes.push(pass);
        }
        Ok(passes)
    }

    pub async fn review_current(
        &self,
        forge: &impl Forge,
        bus: &Bus,
        repo: &str,
        main: &str,
    ) -> Result<()> {
        match Box::pin(self.confirm(forge, bus, repo, main)).await {
            Ok(_) => Ok(()),
            Err(Error::Invalid(reason)) => Err(Error::LandingStopped(reason)),
            Err(e) => Err(e),
        }
    }

    pub async fn confirm(
        &self,
        forge: &impl Forge,
        bus: &Bus,
        repo: &str,
        main: &str,
    ) -> Result<Option<policy::SolApproval>> {
        let f = self.facts;
        let Some(Ok(authors)) = &f.authors else {
            return Ok(None);
        };
        let pr = f.pr.number;
        let bound = crate::authors::bound(bus, repo, pr, &f.pr.branch, self.closes).await?;
        if bound.families != *authors {
            return Err(crate::invalid("ROLE-11 authors changed before dispatch"));
        }
        let mut approval = None;
        if policy::gpt(authors) {
            let head = &f.pr.head;
            let seen = receipts(bus, self.settings, repo, pr).await?;
            let eligible = stack::eligible_receipts(forge, repo, main, seen).await?;
            let verified = Box::pin(policy::VerifiedReviews::read(
                bus,
                self.settings,
                repo,
                pr,
                (head, main),
                clean_at_head(&eligible, head),
            ))
            .await?;
            // Late ledger and host changes need not advance the Notes stream.
            // Compare the exact head's receipts and bindings as well as judging
            // the new round, so another eligible reviewer cannot replace it.
            let unchanged = f.receipts.as_ref().is_none_or(|read| {
                read.as_ref().is_ok_and(|old| {
                    old.iter()
                        .filter(|r| r.receipt.head == *head)
                        .eq(eligible.iter().filter(|r| r.receipt.head == *head))
                }) && bound.seats == f.author_seats
            });
            if !unchanged || f.verified != verified {
                return Err(crate::invalid(
                    "ROLE-11 first review changed before dispatch",
                ));
            }
            let review = judge_reviews(
                authors,
                &bound.seats,
                verified.as_ref(),
                f.signoff.as_ref(),
                &eligible,
            )
            .at(head);
            if review.verdict() != Some(Verdict::Clean) {
                return Err(crate::invalid(
                    "ROLE-11 review requirement or receipts changed before dispatch",
                ));
            }
            if let Some(i) = review.sol_only() {
                let clean = &eligible[i];
                approval = Some(policy::SolApproval {
                    main: main.to_owned(),
                    head: head.clone(),
                    reviewer: clean.sender.clone(),
                    model: clean.receipt.model.clone(),
                });
            }
        }
        Ok(approval)
    }
}

/// The gate's merge, from read point 2 to the record of what it came to (hgl-ai#123, the
/// fencing design). Every record change is fenced by the landing lock: once another holder
/// has written its epoch, it fails ([`Error::LeaseLost`]) and nothing more is written. The
/// hold and the lease are checked right before each forge call ([`Guard`]); a hold before a
/// read is a failed read: PARTIAL when the merge is evidenced (rule 0a), else HOLD. Hub
/// writes are not held: they record what the forge answered.
#[allow(clippy::too_many_arguments)]
async fn merge_step<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    pr: &Pr,
    main: &str,
    line: &str,
    advisory: Option<&str>,
    same_patch: bool,
    carried: &[String],
    opts: &Opts,
    lock: Option<&LandLock>,
    declared_closing: &[IssueRef],
    review: DispatchReview<'_>,
) -> Result<Outcome> {
    let head = pr.head.as_str();
    let g = Guard::new(bus, lock.map(|l| l as _));
    let held = |until: &str| Ok(intent::held(repo, number, head, until));
    let change = async |c: &Change| -> Result<()> {
        #[cfg(test)]
        if matches!(c, Change::Write(p) if p.sent && p.merge().is_none())
            && STALL_SENT.try_with(|started| started.notify_one()).is_ok()
        {
            return std::future::pending().await;
        }
        match (bus, lock) {
            (None, _) => Ok(()),
            (Some(b), Some(l)) => intent::change(b, l, repo, number, c).await,
            (Some(_), None) if *c == Change::Keep => Ok(()),
            (Some(_), None) => Err(Error::Invalid(format!(
                "{repo} #{number}: a landing record is written only under the landing lock"
            ))),
        }
    };
    if let Some(l) = lock {
        l.confirm(&format!("merging {repo} #{number}")).await?;
    }
    // Read point 2: the record and `landed.log` again, the pull request the gate's last
    // read. Anything but MERGE: no intent, no merge request.
    let (v, record) =
        landing::assess_read(bus, repo, number, head, Ok(pr.clone()), Put::NotSent).await;
    match v {
        Landing::Merge(_) => {}
        v => return v.outcome(repo, number, head),
    }
    // Verify the forge is ready to accept a landing merge at this exact `(main, head)`
    // before writing the landing intent (e.g. GitHub's speculative test merge commit, or
    // Forgejo's mergeable state against live main).
    if s.train_allowed(repo) {
        let checked = Guarded::new(forge, g);
        match checked.landing_merge_ready(repo, pr, main, head).await {
            Ok(true) => {}
            Ok(false) => {
                return Ok(Outcome::new(
                    Kind::Wait,
                    format!(
                        "{repo} #{number}: waiting for forge merge readiness at current main and head WAIT"
                    ),
                    true,
                    head,
                ));
            }
            Err(Error::Held { until, .. }) => return held(&until),
            Err(e) => return Err(e),
        }
    }
    // The intent's rows 1, 8 and 12: the record this request is sent under. A pin source's
    // intent owes the pins from here on (the fencing design, section 4).
    let pins = s.pin_sources().contains(&repo);
    let mut begun =
        match intent::begin(opts.by, head, &pr.branch, pins, same_patch, record.as_ref()) {
            Ok(b) => b,
            Err(why) => return Landing::Blocked(why).outcome(repo, number, head),
        };
    if begun.fresh
        && let Change::Write(p) = &mut begun.change
    {
        p.hosted_advisory = advisory.map(str::to_owned);
    }
    // The lease's max age, read before the request.
    let lease = match (lock, bus) {
        (Some(_), Some(b)) => Some(b.locks_max_age().await?),
        _ => None,
    };
    // Row 1: the hold read and the lease confirmed before the intent is written, so a hold
    // writes no intent (r5's finding 12 on #257).
    match g
        .check(&format!("writing the intent of {repo} #{number}"))
        .await
    {
        Ok(()) => {}
        Err(Error::Held { until, .. }) => return held(&until),
        Err(e) => return Err(e),
    }
    if let (Some(previous), Some(bus), Some(lock)) = (&record, bus, lock)
        && previous.closed_stage.is_some()
        && !Box::pin(intent::archive_closure(bus, lock, repo, number, previous)).await?
    {
        return Landing::Blocked("previous Land ask still active".into())
            .outcome(repo, number, head);
    }
    // The intent first, fenced: no request when it cannot be written.
    change(&begun.change).await?;
    let mut rec = match &begun.change {
        Change::Write(p) => Some(p.as_ref().clone()),
        _ => record,
    };
    if opts.by == Lander::Coordinator {
        let checked = Guarded::new(forge, g);
        let safe = async {
            if checked.main_head(repo).await? != main {
                return Ok(false);
            }
            let eligible = crate::tier::auto_land_block_with_forge(
                &checked,
                s,
                repo,
                number,
                head,
                bus,
                opts.closes,
            )
            .await?
            .is_none();
            Ok::<_, Error>(eligible && checked.main_head(repo).await? == main)
        }
        .await;
        if !matches!(safe, Ok(true)) {
            if begun.fresh {
                change(&Change::Delete).await?;
            }
            if let Err(e) = safe
                && crate::guard::not_github(&e)
            {
                return Err(e);
            }
            return Ok(Outcome::new(
                Kind::Wait,
                "automatic landing labels or target changed WAIT".into(),
                true,
                head,
            ));
        }
    }
    let now = tokio::time::Instant::now();
    let reconcile_until = opts.pinned_main.and(opts.merge_until);
    let poll_until = reconcile_until
        .map(|end| {
            now + end
                .saturating_duration_since(now)
                .saturating_sub(merge::POLL_EVERY)
        })
        .or(opts.merge_until);
    let until = merge::until(now, poll_until, lease);
    let target = LandingTarget::new(s, repo, number, head)?;
    // A restart may be about to make the first request on a recovered intent.
    // Remember that proof before dispatch clears it in the durable record.
    let first_request = rec.as_ref().is_some_and(|p| p.pre_dispatch && !p.sent);
    let (submission, approval_id) = match Box::pin(merge::approved_request_with(
        forge,
        &target,
        main,
        bus,
        lock,
        rec.as_ref(),
        Some(review),
        (opts.by == Lander::Coordinator).then_some((s, repo, opts.closes)),
        opts.checked_ask.map(|ask| (s, ask)),
        &s.review_bot,
        carried,
        declared_closing,
    ))
    .await
    {
        Ok(a) => a,
        Err(e @ Error::LandingStopped(_)) if opts.checked_ask.is_some() => {
            if begun.fresh {
                change(&Change::Delete).await?;
            }
            return Err(e);
        }
        // Stopped before it was sent: a fresh intent has no request in, and goes; one found
        // there is kept as it was.
        Err(Error::Held { until, .. }) => {
            if begun.fresh {
                change(&Change::Delete).await?;
            }
            return held(&until);
        }
        Err(e) => return Err(e),
    };
    let merge::Submission { asked, mut failure } = submission;
    let first = match &asked {
        merge::Asked::Done(m) => m.clone(),
        merge::Asked::Accepted { uuid, .. } => Merge::Pending {
            uuid: Some(uuid.clone()),
            why: "accepted".into(),
            stop: None,
        },
    };
    // Rows 3 and 4: a request that may be in makes the intent sent, its id with it, before
    // anything else (the poll included), so no later refusal deletes it. Not held: it
    // records what the forge answered. A failure to write it after the forge reported the merge is
    // PARTIAL (rule 0a): the merge is evidenced.
    // A checked Land ask on Forgejo already journaled the exact merge under
    // this lease before deleting its stage. Do not overwrite it with the
    // pre-dispatch snapshot, which knows only the head.
    if let Some(p) = rec.as_mut()
        && !(opts.checked_ask.is_some() && matches!(first, Merge::Merged { .. }))
    {
        let c = intent::sent(p, &first, first_request, failure.as_mut());
        if c != Change::Keep {
            // A synchronous success is already evidence. Its fenced sent write
            // shares the read-back budget, even before we enter reconciliation.
            let write = change(&c);
            let written = match (&first, reconcile_until) {
                (Merge::Merged { .. }, Some(end)) => {
                    let evidence = ReportedMerge {
                        repo: repo.into(),
                        number,
                        head: head.into(),
                        left: left_of(None, opts.after, &s.wrapper),
                    };
                    let _ = RECORDING_MERGE.try_with(|slot| slot.set(Some(evidence)));
                    let result = tokio::time::timeout_at(end, write).await;
                    let _ = RECORDING_MERGE.try_with(std::cell::Cell::take);
                    result.unwrap_or_else(|_| Err(Error::LandingStopped(format!(
                        "reconciliation deadline reached while recording the sent intent for {head}"
                    ))))
                }
                _ => write.await,
            };
            match written {
                Ok(()) => {}
                // Reported merged: the merge is evidenced, a lost lease included (r5's
                // finding 13 on #257).
                Err(e) if matches!(first, Merge::Merged { .. }) => {
                    let left = left_of(None, opts.after, &s.wrapper);
                    return Outcome::partial(repo, number, head, None, &left, e);
                }
                Err(e) => return Err(e),
            }
            if let Change::Write(n) = c {
                *p = *n;
            }
        }
    }
    let mut res = match asked {
        merge::Asked::Done(m) => m,
        merge::Asked::Accepted { uuid, last } => {
            let schedule = merge::PollSchedule::Until {
                deadline: until,
                every: merge::POLL_EVERY,
            };
            #[cfg(test)]
            let schedule = opts
                .merge_poll_ticks
                .map_or(schedule, |n| merge::PollSchedule::Ticks(0..n));
            merge::poll_on(forge, bus, repo, number, &uuid, last, schedule).await
        }
    };
    if let Merge::Held { until, .. } = &res {
        return held(until);
    }
    // Keep the accepted request outside the cancellable read-back. A later
    // retry can reconcile its already recorded UUID. If the read shows a merge
    // before the hub stalls, preserve that stronger evidence instead.
    let reported = matches!(res, Merge::Merged { .. });
    let pending = match &res {
        Merge::Pending {
            uuid: Some(id),
            stop,
            ..
        } => Some((id.clone(), stop.clone())),
        _ => None,
    };
    let deadline = reconcile_until.filter(|_| reported || pending.is_some());
    let evidenced = |seen: Option<(String, Option<String>)>, e: Error| {
        let left = left_of(None, opts.after, &s.wrapper);
        let (h, m) = seen.unwrap_or((head.to_string(), None));
        Outcome::partial(repo, number, &h, m.as_deref(), &left, e)
    };
    let mut shown = None;
    let reconcile = Box::pin(async {
        let approval =
            merge::retire_stale_approval(forge, &target, bus, lock, approval_id, &res).await;
        if let Merge::Failed { why, uuid, .. } = &mut res
            && let Some(p) = &rec
        {
            intent::restore_failure(p, Some(uuid), why);
        }
        // Normally the read-back verdict settles the poll and retirement in one write.
        // If cleanup or read-back stops early, saving just the diagnostic is best-effort.
        let save_failure = async || -> Result<()> {
            if let Some(p) = &rec {
                change(&intent::failed_poll(p, &res, false)).await?;
            }
            Ok(())
        };
        if let Err(e) = approval {
            save_failure().await?;
            return Err(e);
        }
        let (put, stop) = match &res {
            Merge::Merged { .. } => (Put::ReportedMerged, None),
            Merge::Pending { stop, .. } => (Put::Accepted(failure), stop.clone()),
            Merge::Held { .. } => unreachable!("returned above"),
            Merge::NoAnswer { why, stop } => {
                eprintln!("{repo} #{number}: the merge request got no answer ({why})");
                (Put::NoAnswer, stop.clone())
            }
            Merge::Refused { why, stop } => (Put::Refused(why.clone()), stop.clone()),
            Merge::Failed { why, .. } => (Put::Refused(why.clone()), None),
        };
        // The hold, read again before the read back (and before each read of it). Held, or a
        // read that failed (the hold's own included): reported merged, the merge is evidenced
        // (rule 0a): PARTIAL; else a hold is HOLD (r5's finding 13 on #257).
        let after = match read_back(forge, bus, repo, number, reported).await {
            Err(e) if reported => return evidenced(None, e),
            Err(Error::Held { until, .. }) => {
                save_failure().await?;
                return held(&until);
            }
            after => after,
        };
        shown = after
            .as_ref()
            .ok()
            .filter(|p| p.merged && p.base == "main" && p.head.eq_ignore_ascii_case(head))
            .map(|p| {
                (
                    p.head.clone(),
                    p.merge_commit.clone().filter(|m| !m.is_empty()),
                )
            });
        // Read point 3: the pull request, then the lease confirmed ours, then the record and
        // `landed.log`, then the verdict, then the change (fenced).
        if let Some(l) = lock
            && let Err(e) = l
                .confirm(&format!(
                    "recording the merge request's result for {repo} #{number}"
                ))
                .await
        {
            return if reported || shown.is_some() {
                evidenced(shown.take(), e)
            } else {
                Err(e)
            };
        }
        let (v, record) = landing::assess_read(bus, repo, number, head, after, put).await;
        let (v, obsolete) = intent::resolve(opts.by, v, record.as_ref(), None);
        // A failed required transition stops the caller before it can retry GitHub over
        // an unsettled record (r5's finding 2 on #257).
        let settle = change;
        match v {
            // Row 5: the owner records the merge.
            Landing::Confirmed(m, _) => {
                if deadline.is_some() {
                    shown = Some((m.head().to_owned(), Some(m.merge().to_owned())));
                }
                let mut c = intent::merged(record.as_ref(), &m, opts.by);
                if reported && let Change::Write(p) = &mut c {
                    p.hosted_advisory = advisory.map(str::to_owned);
                }
                if let Err(e) = change(&c).await {
                    let left = left_of(None, opts.after, &s.wrapper);
                    // The head GitHub shows merged, not the one asked for: a replaced intent's
                    // merge is not this head's (r5 at 7c22d907 on #252).
                    return Outcome::partial(repo, number, m.head(), Some(m.merge()), &left, e);
                }
                Ok(Outcome::landed(
                    Kind::Merged,
                    format!("{line} -> MERGED {} MERGED", short(m.merge())),
                    &m,
                ))
            }
            // Row 8 at the read back: closed, merged otherwise, or open at another head, with
            // nothing claimed: nothing can merge from the intent; it goes.
            v @ Landing::Obsolete(_) => {
                settle(&obsolete).await?;
                v.outcome(repo, number, head)
            }
            // Refused, still open, nothing claimed (rule 9): the intent goes when no request
            // of it may be in (rows 2, 2a, 6); the outcome is the verdict's, refused
            // credentials and a rate limit the caller's.
            v @ Landing::Refused(_) => {
                if let Some(p) = record.as_ref() {
                    settle(&intent::refused(p, &res, first_request)).await?;
                }
                match stop {
                    Some(stop) => Err(stop.into_error()),
                    None => v.outcome(repo, number, head),
                }
            }
            // A request that got no answer, or accepted and its poll stopped, waiting: the
            // intent is kept, the error the caller's (rows 3, 7, 2a).
            Landing::Wait(_) if stop.is_some() => Err(stop.expect("matched").into_error()),
            Landing::Wait(why) => {
                let why = match &pending {
                    Some((id, _)) => format!("{why} (request {})", single_line(id, 64)),
                    None => why,
                };
                Landing::Wait(why).outcome(repo, number, head)
            }
            Landing::Unread(e) if matches!(stop, Some(merge::Stop::Unsupported(_))) => {
                if matches!(e, Error::Unsupported(_)) {
                    Err(e)
                } else {
                    Err(stop.expect("matched").into_error())
                }
            }
            Landing::WaitAfterMerge { head, .. } if stop.is_some() => {
                let left = left_of(None, opts.after, &s.wrapper);
                Outcome::partial(
                    repo,
                    number,
                    &head,
                    None,
                    &left,
                    stop.expect("matched").into_error(),
                )
            }
            // Rows 5a and 17–19 keep the intent exactly as read, including its revision.
            v => {
                let left = left_of(None, opts.after, &s.wrapper);
                v.outcome_with(repo, number, head, &left)
            }
        }
    });
    let Some(end) = deadline else {
        return reconcile.await;
    };
    if tokio::time::Instant::now() >= end {
        drop(reconcile);
    } else if let Ok(result) = tokio::time::timeout_at(end, reconcile).await {
        return result;
    }
    if let Some((id, stop)) = pending
        && shown.is_none()
    {
        if let Some(stop) = stop {
            return Err(stop.into_error());
        }
        return Landing::Wait(format!(
            "merge accepted, not done yet ({}), reconciliation deadline reached",
            single_line(&id, 64)
        ))
        .outcome(repo, number, head);
    }
    evidenced(
        shown,
        Error::LandingStopped("merge reconciliation deadline reached".into()),
    )
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) use owner_questions::check as check_owner_questions;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::forge::http::{Method, Reply};
    use crate::testutil::{
        fixture,
        forgejo::{Fixture, Hook},
        json, settings, without_receipts,
    };

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
    const REPO: &str = "alpha";

    /// Facts under which the gate merges.
    fn allowed() -> Facts {
        Facts {
            pr: Pr::from_rest(&json("pr-open.json")).unwrap(),
            main: Some(MAIN.into()),
            verdict_base: None,
            train_conflict: false,
            threads: Some(BlockingThreads::default()),
            behind: Some(0),
            predecessor: Some(None),
            parents: Some(vec!["p".repeat(40)]),
            verdicts: None,
            checks: Some(vec![]),
            mine: None,
            theirs: None,
            comparison: Some(Vec::new()),
            pr_files: Some(pr_files(json("pr-files.json").as_array().unwrap())),
            diff: Some(Ok(fixture("pr.diff"))),
            update_files: None,
            receipts: Some(Ok(vec![seen("r1", receipt())])),
            signoff: None,
            signoff_files: None,
            owner_question: None,
            author_seats: Default::default(),
            authors: Some(Ok(vec![Family::Kimi])),
            verified: None,
            receipt_carry: None,
            same_patch: None,
            declared: Vec::new(),
            generated_carry: None,
            generated_proof: None,
            tier: Some(LandingTier::Labeled(3)),
            declared_closing: Some(Box::new([])),
            closing_block: Some(None),
        }
    }

    /// A clean review receipt of `alpha#7` at `HEAD` by `r1`, family claude.
    fn receipt() -> ReviewReceipt {
        state::parse_receipt(&fixture("receipt.json")).expect("PROTO-19 JSON")
    }

    fn seen(sender: &str, receipt: ReviewReceipt) -> SeenReceipt {
        SeenReceipt {
            source_seq: 1,
            sender: sender.into(),
            receipt,
        }
    }

    fn receipt_check<'a>(
        authors: &std::result::Result<Vec<Family>, String>,
        receipts: &'a std::result::Result<Vec<SeenReceipt>, String>,
        head: &str,
    ) -> std::result::Result<&'a SeenReceipt, (String, bool)> {
        let facts = Facts {
            authors: Some(authors.clone()),
            receipts: Some(receipts.clone()),
            ..Facts::default()
        };
        explain_receipt(authors, receipts, head, review_evidence(&facts).at(head))
    }

    fn rules() -> GateRules {
        settings().gate_rules(REPO)
    }

    /// Compare the scratch proof with the landing decision for a review at the parent.
    #[cfg(feature = "integration-tests")]
    pub(super) async fn gate_carries(
        path: &std::path::Path,
        parent: &str,
        main: &str,
        head: &str,
        tree: &str,
        files: (&str, &str),
    ) -> bool {
        let fx = crate::testutil::forgejo::Fixture::with_clone_url(REPO, path.to_str().unwrap());
        fx.api.set(|r| {
            r.main = main.into();
            r.parents
                .insert(head.into(), vec![parent.into(), main.into()]);
            r.root_from_git(path, head, tree);
        });
        let automatic = fx
            .run(async {
                let forge = crate::forge::for_repo(&fx.gh, &fx.s, REPO).unwrap();
                matches_branch_update(&forge, &fx.s, REPO, parent, main, head)
                    .await
                    .unwrap()
            })
            .await;
        let mut f = allowed();
        f.main = Some(main.into());
        f.pr.head = head.into();
        f.parents = Some(vec![parent.into(), main.into()]);
        let mut review = receipt();
        review.head = parent.into();
        f.receipts = Some(Ok(vec![seen("r1", review)]));
        let list = |file: &str| FileList {
            files: vec![file.into()],
            whole: true,
        };
        f.update_files = Some((list(files.0), list(files.1)));
        f.receipt_carry = Some(Ok(automatic.then(|| vec![parent.into()])));
        match decide(&f, REPO, head, &rules(), &Opts::default()) {
            Step::Merge(line) => line.contains("reviewed parent"),
            Step::Done(o) if o.line.contains("reviewed no") => false,
            other => panic!("unexpected gate decision: {other:?}"),
        }
    }

    fn outcome(f: &Facts, rules: &GateRules, opts: &Opts) -> Outcome {
        match decide(f, REPO, HEAD, rules, opts) {
            Step::Done(o) => o,
            other => panic!("not done: {other:?}"),
        }
    }

    fn blocked(f: &Facts, word: &str) {
        let o = outcome(f, &rules(), &Opts::default());
        assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
        assert!(o.line.contains(word), "{}", o.line);
        assert!(o.line.ends_with("BLOCKED"));
    }

    #[test]
    fn a_held_pr_cannot_pass_the_gate_even_in_a_dry_run() {
        let mut f = allowed();
        f.pr.held = true;
        blocked(&f, "hold label");
    }

    #[test]
    fn release_gate_refuses_a_push_even_when_it_only_merges_current_main() {
        let mut f = allowed();
        f.pr.branch = format!("release-bump/alpha/1.2.3/{MAIN}");
        f.pr.head = "b".repeat(40);
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        blocked(&f, "head moved");
    }

    #[test]
    fn train_detects_failed_checks_before_review_completes() {
        let mut f = allowed();
        f.receipts = Some(Ok(vec![]));
        f.checks = Some(vec![run("ci", "completed", Some("failure"))]);
        let opts = Opts {
            train: true,
            ..Default::default()
        };
        let o = outcome(&f, &rules(), &opts);
        assert_eq!(o.kind(), Kind::Blocked);
        assert!(!o.retry);
        assert!(o.line.contains("checks failed"));
    }

    /// The fencing design's section 5 (r5's findings 4 and 5, 6 and 10 on hgl-ai#241): a
    /// pull request or comparison missing a field a verdict uses, or with one malformed, is
    /// a failed read, never a value with an empty field.
    #[test]
    fn incomplete_answers_are_failed_reads() {
        let edit = |name: &str, f: &dyn Fn(&mut Value)| {
            let mut v = json(name);
            f(&mut v);
            v
        };
        let drop = |v: &mut Value, path: &[&str]| {
            let (last, parents) = path.split_last().unwrap();
            let mut x = v;
            for p in parents {
                x = x.get_mut(*p).unwrap();
            }
            x.as_object_mut().unwrap().remove(*last);
        };
        let set = |v: &mut Value, path: &[&str], to: Value| {
            let (last, parents) = path.split_last().unwrap();
            let mut x = v;
            for p in parents {
                x = x.get_mut(*p).unwrap();
            }
            x[*last] = to;
        };
        for name in ["pr-open.json", "pr-merged.json"] {
            assert!(Pr::from_rest(&json(name)).is_ok(), "{name}");
            for path in [
                &["state"][..],
                &["merged"],
                &["head", "sha"],
                &["head", "ref"],
                &["base", "ref"],
                // r5's findings 3 and 4 on #252: no member defaults.
                &["merge_commit_sha"],
                &["draft"],
                &["mergeable"],
                &["mergeable_state"],
            ] {
                let v = edit(name, &|v| drop(v, path));
                assert!(Pr::from_rest(&v).is_err(), "{name} without {path:?}");
            }
            for (path, to) in [
                (&["state"][..], Value::from("merged")),
                (&["merged"], Value::from("false")),
                (&["head", "sha"], Value::from("abc")),
                (&["head", "ref"], Value::from("")),
                (&["base", "ref"], Value::from("")),
                (&["merge_commit_sha"], Value::from("")),
                (&["merge_commit_sha"], Value::from(7)),
                (&["draft"], Value::from("true")),
                (&["draft"], Value::Null),
                (&["mergeable"], Value::from("false")),
                (&["mergeable"], Value::from(1)),
                (&["mergeable_state"], Value::from("")),
                (&["mergeable_state"], Value::from("CLEAN")),
                (&["mergeable_state"], Value::from("whatever")),
                (&["mergeable_state"], Value::Null),
            ] {
                let v = edit(name, &|v| set(v, path, to.clone()));
                assert!(Pr::from_rest(&v).is_err(), "{name} with {path:?} = {to}");
            }
            // An explicit null: no merge commit; `mergeable` null: not computed yet.
            let v = edit(name, &|v| set(v, &["merge_commit_sha"], Value::Null));
            assert_eq!(Pr::from_rest(&v).unwrap().merge_commit, None, "{name}");
            let v = edit(name, &|v| {
                set(v, &["mergeable"], Value::Null);
                set(v, &["mergeable_state"], "unknown".into());
            });
            let p = Pr::from_rest(&v).unwrap();
            assert_eq!((p.mergeable, p.mergeable_state.as_str()), (None, "UNKNOWN"));
        }
        // Merged but open: the answer disagrees with itself.
        let v = edit("pr-merged.json", &|v| set(v, &["state"], "open".into()));
        assert!(Pr::from_rest(&v).is_err());
        // A comparison: the list must be there, each file named; an empty list is whole.
        assert!(compare_files(&serde_json::json!({"ahead_by": 1})).is_err());
        assert!(compare_files(&serde_json::json!({"files": null})).is_err());
        assert!(compare_files(&serde_json::json!({"files": [{"status": "added"}]})).is_err());
        assert!(compare_files(&serde_json::json!({"files": [{"filename": ""}]})).is_err());
        let empty = compare_files(&serde_json::json!({"files": []})).unwrap();
        assert!(empty.whole && empty.files.is_empty());
        let many: Vec<Value> = (0..300)
            .map(|i| serde_json::json!({ "filename": format!("f{i}") }))
            .collect();
        assert!(
            !compare_files(&serde_json::json!({ "files": many }))
                .unwrap()
                .whole
        );
    }

    #[test]
    fn rest_shapes() {
        let pr = Pr::from_rest(&json("pr-open.json")).unwrap();
        assert_eq!(
            (pr.number, pr.head.as_str(), pr.mergeable_state.as_str()),
            (7, HEAD, "CLEAN")
        );
        assert_eq!(
            (pr.branch.as_str(), pr.base.as_str(), pr.draft),
            ("codex/980-format-patterns", "main", false)
        );
        let merged = Pr::from_rest(&json("pr-merged.json")).unwrap();
        assert!(merged.merged);
        assert_eq!(
            merged.merge_commit.as_deref(),
            Some("01e99ea5e46457bac035ca8a2699b6b6575b32ed")
        );
        let checks = latest_checks(&[json("check-runs.json")]);
        let lint = checks.iter().find(|c| c.name == "lint").unwrap();
        assert_eq!(
            (lint.id, lint.conclusion.as_deref()),
            (30, Some("success")),
            "the re-run counts"
        );
        assert!(
            checks
                .iter()
                .find(|c| c.name == "test (windows-latest)")
                .unwrap()
                .failed()
        );
        let cmp = compare_files(&json("compare.json")).unwrap();
        assert_eq!(cmp.files, ["Cargo.lock", "crates/x/src/lib.rs"]);
        assert!(cmp.whole);
        let pages = [json("threads-page1.json"), json("threads-page2.json")];
        let parsed = crate::forge::github::parse_review_threads(&pages, "o/r", 7).unwrap();
        assert_eq!(unresolved_threads(&parsed, "").other, 2);
    }

    #[test]
    fn allowed_case_merges() {
        let f = allowed();
        match decide(&f, REPO, HEAD, &rules(), &Opts::default()) {
            Step::Merge(line) => {
                assert_eq!(
                    line,
                    "alpha #7 codex/980-format-patterns CLEAN head 1f461fa7 unresolved 0 behind 0 reviewed head receipt r1/claude checks 0/0 passed"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn needs_facts_one_at_a_time() {
        let mut f = allowed();
        f.main = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Need(Need::Main)
        );
        let mut f = allowed();
        f.diff = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::NeedApproved(Need::Diff)
        );
        let mut f = allowed();
        f.threads = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Need(Need::Unresolved)
        );
    }

    #[test]
    fn merged_and_closed() {
        let mut f = allowed();
        f.pr.state = "closed".into();
        blocked(&f, "closed");
    }

    /// hgl-ai#123, part 1 (one verdict): the gate does not judge a merge. It decides on the
    /// read the landing's verdict was MERGE on, never a merged one; given one, at any head or
    /// base, it is BLOCKED with nothing landed, not a WAIT to retry.
    #[test]
    fn the_gate_does_not_judge_a_merged_read() {
        let mut f = allowed();
        f.pr.merged = true;
        for base in ["main", "release"] {
            f.pr.base = base.into();
            let o = outcome(&f, &rules(), &Opts::default());
            assert_eq!(
                (o.kind, o.retry),
                (Kind::Blocked, false),
                "{base}: {}",
                o.line
            );
            assert!(o.landed_merge().is_none());
        }
    }

    /// hgl-ai#123, part 1 (r6 at 0b35e60e, P2): success and landed status stand on the
    /// `LandedMerge`, not on a kind.
    #[test]
    fn landed_status_needs_the_landed_merge() {
        let blocked = Outcome::new(Kind::Blocked, "x BLOCKED".into(), false, HEAD);
        assert!(!blocked.satisfied() && !blocked.is_landed());
        assert!(blocked.clone().into_landed().is_err());
        let m = LandedMerge::for_test(HEAD, "01e99ea5e46457bac035ca8a2699b6b6575b32ed");
        for kind in [Kind::Merged, Kind::AlreadyMerged, Kind::Resumed] {
            let o = Outcome::landed(kind, "MERGED".into(), &m);
            assert!(o.satisfied(), "{kind:?}");
            assert_eq!(o.is_landed(), kind != Kind::AlreadyMerged, "{kind:?}");
            let l = o.into_landed().expect("landed");
            assert_eq!(l.merge(), &m);
        }
        // `PARTIAL` after a merge keeps its identity, but is no success.
        let p = Outcome::landed(Kind::Merged, "MERGED".into(), &m).into_partial("x PARTIAL".into());
        assert_eq!(
            (p.kind(), p.head(), p.merge_commit()),
            (Kind::Partial, HEAD, Some(m.merge()))
        );
        assert!(!p.satisfied() && p.landed_merge().is_none());
    }

    /// hgl-ai#123, part 1: a landed kind exists only on a `LandedMerge`.
    #[test]
    #[should_panic(expected = "built only by Outcome::landed")]
    fn a_landed_kind_needs_a_landed_merge() {
        let _ = Outcome::new(Kind::Merged, "merged".into(), false, HEAD);
    }

    #[test]
    fn head_must_be_exact() {
        let mut f = allowed();
        f.pr.head = "e".repeat(40);
        f.parents = Some(vec!["d".repeat(40), MAIN.into()]);
        blocked(&f, "head moved");
        // The update merge of the asked head onto the present main is the same head, when
        // main moved only in files it does not touch.
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Need(Need::UpdateFiles)
        );
        f.update_files = Some((
            compare_files(&json("compare.json")).unwrap(),
            compare_files(&json("compare-docs.json")).unwrap(),
        ));
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Need(Need::ReceiptCarry)
        );
        f.receipt_carry = Some(Ok(None));
        blocked(&f, "no clean review receipt");
        f.receipt_carry = Some(Ok(Some(vec![HEAD.into()])));
        f.threads.as_mut().unwrap().bot.insert(HEAD.into(), 1);
        blocked(&f, "unresolved bot P0/P1 threads at carried commit");
        f.threads.as_mut().unwrap().bot.clear();
        match decide(&f, REPO, HEAD, &rules(), &Opts::default()) {
            Step::Merge(line) => assert!(line.contains("reviewed parent"), "{line}"),
            other => panic!("{other:?}"),
        }
        // Onto a main that has moved since, it is not.
        f.parents = Some(vec![HEAD.into(), "9".repeat(40)]);
        blocked(&f, "head moved");
    }

    /// Carbon's check 5: a branch brought up to date onto a `main` that moved in a file it
    /// touches, or in a global path, is not reviewed by its parent's clean review.
    #[test]
    fn a_reviewed_parent_does_not_cover_main_moving_under_it() {
        let rules = settings().gate_rules("hgl_spec");
        let mut f = allowed();
        f.pr.head = "3".repeat(40);
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        f.receipt_carry = Some(Ok(Some(vec![HEAD.into()])));
        let mine = FileList {
            files: vec!["spec/rules.md".into()],
            whole: true,
        };
        let check = |f: &Facts, theirs: &[&str], whole: bool| {
            let mut f = f.clone();
            f.update_files = Some((
                mine.clone(),
                FileList {
                    files: theirs.iter().map(|t| t.to_string()).collect(),
                    whole,
                },
            ));
            decide(&f, "hgl_spec", HEAD, &rules, &Opts::default())
        };
        for (theirs, whole, word) in [
            (&["spec/rules.md"][..], true, "spec/rules.md"),
            (&["Cargo.toml"][..], true, "Cargo.toml"),
            (&["docs/y.md"][..], false, "not known whole"),
        ] {
            match check(&f, theirs, whole) {
                Step::Done(o) => {
                    assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
                    assert!(o.retry, "a review at the head may still come");
                    assert!(
                        o.line.contains("reviewed no")
                            && o.line
                                .contains("the reviewed parent is not enough: main moved in")
                            && o.line.contains(word),
                        "{}",
                        o.line
                    );
                }
                s => panic!("{theirs:?}: {s:?}"),
            }
        }
        assert!(
            matches!(check(&f, &["docs/y.md"], true), Step::Merge(l) if l.contains("reviewed parent"))
        );
        // A review at the merge head itself is the head's.
        let mut at = f.clone();
        let mut direct = receipt();
        direct.head.clone_from(&at.pr.head);
        at.receipts = Some(Ok(vec![seen("r1", direct)]));
        assert!(
            matches!(decide(&at, "hgl_spec", HEAD, &rules, &Opts::default()), Step::Merge(l) if l.contains("reviewed head"))
        );
    }

    #[test]
    fn owner_check_requires_the_same_repository_and_task_number() {
        let issue = forge::IssueRef::new("owner/demo", 7);
        let mut task = forge::TierIssue {
            full_repo: "Owner/Demo".into(),
            number: 7,
            is_pull_request: false,
            labels: vec!["complexity:simple".into()],
        };
        assert!(policy::bound_task(&issue, &task));
        task.number = 8;
        assert!(!policy::bound_task(&issue, &task));
        task.number = 7;
        task.full_repo = "other/demo".into();
        assert!(!policy::bound_task(&issue, &task));
    }

    #[test]
    fn gpt_gate_accepts_any_verified_model_and_orders_findings_at_the_exact_head() {
        let mut f = allowed();
        f.authors = Some(Ok(vec![Family::Gpt]));
        let mut sol = receipt();
        sol.family = Family::Gpt;
        sol.model = "gpt-6.2-sol".into();
        let mut astra = sol.clone();
        astra.model = "gpt-6.3-astra".into();
        astra.reviewer = hgl_ai_proto::Seat::new("r2").unwrap();
        let mut stale = astra.clone();
        stale.head = MAIN.into();
        let mut findings = astra.clone();
        findings.verdict = Verdict::Findings;
        let sol = seen("r1", sol);
        let astra = seen("r2", astra);
        let rules = settings().gate_rules(REPO);
        let mut passes = |mut receipts: Vec<SeenReceipt>| {
            for (index, r) in receipts.iter_mut().enumerate() {
                r.source_seq = index as u64 + 1;
            }
            f.verified = Some(policy::VerifiedReviews::fixture(
                receipts.iter().map(|r| (r.source_seq, r.receipt.clone())),
            ));
            f.receipts = Some(Ok(receipts));
            matches!(
                decide(&f, REPO, HEAD, &rules, &Opts::default()),
                Step::Merge(_)
            )
        };
        assert!(passes(vec![seen("r1", receipt())]));
        assert!(passes(vec![sol.clone()]));
        assert!(passes(vec![astra.clone()]));
        assert!(!passes(vec![seen("r2", stale)]));
        assert!(passes(vec![
            sol.clone(),
            seen("r2", findings.clone()),
            astra.clone()
        ]));
        assert!(!passes(vec![sol, astra, seen("r2", findings)]));
    }

    /// ROLE-11: a clean receipt for the head asked, from a family none of the authors used.
    #[test]
    fn a_merge_needs_a_clean_receipt_from_another_family() {
        let r = rules();
        assert!(r.receipt, "required by default");
        let mut f = allowed();
        f.receipts = None;
        f.authors = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::Need(Need::Authors)
        );
        f.authors = Some(Ok(vec![Family::Kimi]));
        assert_eq!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::Need(Need::Receipts)
        );
        let refused = |f: &Facts| outcome(f, &r, &Opts::default());
        // None at all: a receipt may still come.
        f.receipts = Some(Ok(vec![]));
        let o = refused(&f);
        assert!(o.kind == Kind::Blocked && o.retry, "{}", o.line);
        assert!(
            o.line.contains(
                "no clean review receipt at the head from a family other than the authors' (kimi)"
            ),
            "{}",
            o.line
        );
        // From the authors' family: never enough.
        let mut kimi = receipt();
        kimi.family = Family::Kimi;
        f.receipts = Some(Ok(vec![seen("r1", kimi)]));
        let o = refused(&f);
        assert!(
            !o.retry && o.line.contains("from the authors' family (kimi)"),
            "{}",
            o.line
        );
        // A family the task changed to after a failover is an author too.
        f.receipts = Some(Ok(vec![seen("r1", receipt())]));
        f.authors = Some(Ok(vec![Family::Claude, Family::Gpt]));
        assert!(refused(&f).line.contains("authors' family (claude,gpt)"));
        f.authors = Some(Ok(vec![Family::Kimi]));
        // Findings, another head, or a receipt naming a reviewer other than its sender.
        let mut bad = receipt();
        bad.verdict = Verdict::Findings;
        f.receipts = Some(Ok(vec![seen("r1", bad)]));
        assert!(refused(&f).line.contains("have findings"));
        let mut old = receipt();
        old.head = "9".repeat(40);
        f.receipts = Some(Ok(vec![seen("r1", old)]));
        assert!(refused(&f).retry);
        f.receipts = Some(Ok(vec![seen("w1", receipt())]));
        assert!(refused(&f).line.contains("no clean review receipt"));
        // A later clean one counts.
        let mut bad = receipt();
        bad.verdict = Verdict::Findings;
        f.receipts = Some(Ok(vec![seen("r1", bad), seen("r1", receipt())]));
        assert!(matches!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::Merge(_)
        ));
        // No author family known, or nothing read from the hub: blocked, saying so.
        f.authors = Some(Ok(vec![]));
        assert!(refused(&f).line.contains("no author family known"));
        f.authors = Some(Err(NO_HUB.into()));
        assert!(
            refused(&f)
                .line
                .contains("families not read (no hub connection)")
        );
        f.authors = Some(Ok(vec![Family::Kimi]));
        f.receipts = Some(Err(NO_HUB.into()));
        assert!(
            refused(&f)
                .line
                .contains("receipts not read (no hub connection)")
        );
        // Turned off for the repository, or a pull request the tool made: not asked.
        f.receipts = None;
        f.authors = None;
        let off = without_receipts(settings(), &[REPO]).gate_rules(REPO);
        assert!(
            matches!(decide(&f, REPO, HEAD, &off, &Opts::default()), Step::Merge(l) if !l.contains("receipt"))
        );
        let tool = Opts {
            tool_made: true,
            ..Opts::default()
        };
        assert!(matches!(decide(&f, REPO, HEAD, &r, &tool), Step::Merge(_)));
    }

    #[test]
    fn receipt_chronology_applies_to_exact_head_and_carry_selectors() {
        let head = "a".repeat(40);
        let mut clean_ind = receipt();
        clean_ind.head.clone_from(&head);
        let mut findings = clean_ind.clone();
        findings.verdict = Verdict::Findings;
        let mut clean_author = clean_ind.clone();
        clean_author.family = Family::Kimi;
        let mut clean_ind_2 = clean_ind.clone();
        clean_ind_2.reviewer = hgl_ai_proto::Seat::new("r2").unwrap();
        clean_ind_2.family = Family::Gemini;

        let authors = Ok(vec![Family::Kimi]);
        let r_cf = Ok(vec![
            seen("r1", clean_ind.clone()),
            seen("r1", findings.clone()),
        ]);
        let err = receipt_check(&authors, &r_cf, &head).unwrap_err();
        assert!(err.0.contains("have findings"), "{}", err.0);

        // Same-family clean cannot clear prior findings.
        let r_cfa = Ok(vec![
            seen("r1", clean_ind.clone()),
            seen("r1", findings.clone()),
            seen("r1", clean_author.clone()),
        ]);
        let err = receipt_check(&authors, &r_cfa, &head).unwrap_err();
        assert!(err.0.contains("have findings"), "{}", err.0);

        // A later independent clean clears findings.
        let r_cfi = Ok(vec![
            seen("r1", clean_ind.clone()),
            seen("r1", findings.clone()),
            seen("r2", clean_ind_2.clone()),
        ]);
        assert_eq!(
            receipt_check(&authors, &r_cfi, &head)
                .unwrap()
                .receipt
                .reviewer
                .as_str(),
            "r2"
        );

        // Carry map follows the latest eligible verdict at each commit.
        let mut f = allowed();
        f.pr.head.clone_from(&head);
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        f.receipts = Some(r_cf);
        assert_eq!(
            carry_verdicts(&f).get(head.as_str()),
            Some(&Verdict::Findings)
        );
        f.receipts = Some(r_cfa);
        assert_eq!(
            carry_verdicts(&f).get(head.as_str()),
            Some(&Verdict::Findings)
        );
        f.receipts = Some(r_cfi);
        assert_eq!(carry_verdicts(&f).get(head.as_str()), Some(&Verdict::Clean));

        // Ancestor chronology: clean -> findings stops carry; later independent clean restores it.
        let mut anc_clean = receipt();
        anc_clean.head = HEAD.into();
        let mut anc_findings = anc_clean.clone();
        anc_findings.verdict = Verdict::Findings;
        let mut anc_clean_2 = anc_clean.clone();
        anc_clean_2.reviewer = hgl_ai_proto::Seat::new("r2").unwrap();
        anc_clean_2.family = Family::Gemini;

        f.receipts = Some(Ok(vec![
            seen("r1", anc_clean.clone()),
            seen("r1", anc_findings.clone()),
        ]));
        assert_eq!(carry_verdicts(&f).get(HEAD), Some(&Verdict::Findings));
        f.receipts = Some(Ok(vec![
            seen("r1", anc_clean),
            seen("r1", anc_findings),
            seen("r2", anc_clean_2),
        ]));
        assert_eq!(carry_verdicts(&f).get(HEAD), Some(&Verdict::Clean));

        // Selected carry proof ancestors cover ordinary, generated, and same-patch carry.
        let mut ord = allowed();
        ord.receipt_carry = Some(Ok(Some(vec!["c".repeat(40), HEAD.into()])));
        assert_eq!(
            selected_carried_ancestors(&ord),
            ["c".repeat(40), HEAD.into()]
        );

        let (gen_facts, _, _) = generated_facts();
        assert_eq!(
            selected_carried_ancestors(&gen_facts),
            ["b".repeat(40), HEAD.into()]
        );
    }

    #[test]
    fn role_11_uses_the_same_family_for_mixed_case_receipts() {
        use hgl_ai_proto::{Kind, Note, Seat};

        let seat = Seat::new("r1").unwrap();
        let mut body = json("receipt.json");
        body["repo"] = "Owner/alpha".into();
        for (slug, family) in [
            ("claude", Family::Claude),
            ("Claude", Family::Claude),
            ("kimi", Family::Kimi),
            ("Kimi", Family::Kimi),
        ] {
            body["family"] = slug.into();
            let mut note = Note::new(
                seat.clone(),
                Seat::new("coord").unwrap(),
                Kind::Receipt,
                body.to_string(),
            );
            note.repo = Some("alpha".into());
            note.issue = 7;
            note.head = Some(HEAD.into());
            let receipt = state::bound_receipt("owner", &note, false).unwrap();
            assert_eq!(receipt.repo, "alpha");
            let receipts = Ok(vec![seen("r1", receipt)]);
            assert!(receipt_check(&Ok(vec![Family::Gemini]), &receipts, HEAD).is_ok());
            assert!(receipt_check(&Ok(vec![family]), &receipts, HEAD).is_err());
            assert!(receipt_check(&Ok(vec![Family::Gemini]), &receipts, MAIN).is_err());
        }
    }

    /// hgl-ai#1750: the reviewed head, the declared files that differ, and the build that ran
    /// the check, from facts a scripted repository and its builds would give.
    fn generated_facts() -> (Facts, GateRules, String) {
        use generated::{Check, GeneratedCarry, Proof};
        let head = "a".repeat(40);
        let mut f = allowed();
        f.pr.head.clone_from(&head);
        f.declared = vec![hgl_ai_build_client::recipe::Generated {
            step: "check".into(),
            paths: vec!["map.json".into()],
        }];
        let mut rules = rules();
        rules.verdicts = vec!["linux".into()];
        rules.required_checks.clear();
        f.generated_carry = Some(Ok(Some(GeneratedCarry {
            ancestors: vec!["b".repeat(40), HEAD.into()],
            files: vec!["map.json".into()],
            steps: vec!["check".into()],
        })));
        f.verdicts = Some(vec![verdict_at(&head, "linux", true)]);
        f.generated_proof = Some(Proof::Passed(vec![Check {
            step: "check".into(),
            build: "b-17".into(),
            verdict: "linux".into(),
            tree: "c".repeat(40),
        }]));
        (f, rules, head)
    }

    fn verdict_at(head: &str, name: &str, pass: bool) -> VerdictResult {
        let (n, state) = verdict(name, pass);
        let state = match state {
            VerdictState::Pass(v) => VerdictState::Pass(v.replacen(HEAD, head, 1)),
            VerdictState::Fail(v) => VerdictState::Fail(v.replacen(HEAD, head, 1)),
            other => other,
        };
        (n, state)
    }

    #[test]
    fn a_review_carries_over_generated_files_whose_check_passed_on_the_landing_tree() {
        let (mut f, rules, head) = generated_facts();
        let step = |f: &Facts| decide(f, REPO, &head, &rules, &Opts::default());
        // The chain, the builds and their proof are read in that order.
        let (mut asking, ..) = generated_facts();
        asking.generated_carry = None;
        asking.verdicts = None;
        asking.generated_proof = None;
        assert_eq!(step(&asking), Step::Need(Need::GeneratedCarry));
        asking.generated_carry.clone_from(&f.generated_carry);
        assert_eq!(step(&asking), Step::Need(Need::Verdicts));
        asking.verdicts.clone_from(&f.verdicts);
        assert_eq!(step(&asking), Step::Need(Need::GeneratedProof));

        // The line names the reviewed head, the files and the build.
        let Step::Merge(line) = step(&f) else {
            panic!("{:?}", step(&f));
        };
        for fact in [
            format!("receipt carried from {HEAD} over generated files map.json"),
            "step check in build b-17 (linux) on tree cccccccc".to_string(),
        ] {
            assert!(line.contains(&fact), "{fact}: {line}");
        }

        // The step skipped, run on another tree, failed or not run: the reason says which.
        for (proof, why) in [
            (
                generated::Proof::Refused("linux build b-17: step check skipped".into()),
                "step check skipped",
            ),
            (
                generated::Proof::Refused(
                    "linux build b-17 ran check on dddddddddddd, not the tree that lands cccccccccccc"
                        .into(),
                ),
                "not the tree that lands",
            ),
        ] {
            f.generated_proof = Some(proof);
            let Step::Done(o) = step(&f) else {
                panic!("refused")
            };
            assert!(
                o.kind == Kind::Blocked
                    && o.line.contains("do not carry")
                    && o.line.contains(why)
                    && !o.line.contains("receipt carried from"),
                "{}",
                o.line
            );
        }
        // A build still to come is waited for.
        f.generated_proof = Some(generated::Proof::Waiting("linux: queued".into()));
        let Step::Done(o) = step(&f) else {
            panic!("waiting")
        };
        assert!(
            o.kind == Kind::Wait && o.retry && o.waiting_for_verdict,
            "{}",
            o.line
        );
    }

    #[test]
    fn generated_files_carry_nothing_without_a_declaration_a_clean_receipt_or_resolved_threads() {
        let (mut f, rules, head) = generated_facts();
        let step = |f: &Facts| decide(f, REPO, &head, &rules, &Opts::default());
        // No declaration: as today.
        let declared = std::mem::take(&mut f.declared);
        let Step::Done(o) = step(&f) else {
            panic!("no declaration")
        };
        assert!(
            o.kind == Kind::Blocked && o.line.contains("no clean review receipt"),
            "{}",
            o.line
        );
        f.declared = declared;
        // A findings receipt at the head does not carry.
        let mut bad = receipt();
        bad.verdict = Verdict::Findings;
        bad.head.clone_from(&head);
        f.receipts = Some(Ok(vec![seen("r1", receipt()), seen("r1", bad)]));
        let Step::Done(o) = step(&f) else {
            panic!("findings")
        };
        assert!(
            o.kind == Kind::Blocked && !o.line.contains("receipt carried"),
            "{}",
            o.line
        );
        f.receipts = Some(Ok(vec![seen("r1", receipt())]));
        // No clean receipt in the chain.
        f.receipts = Some(Ok(vec![]));
        let Step::Done(o) = step(&f) else {
            panic!("no receipt")
        };
        assert!(
            o.kind == Kind::Blocked && !o.line.contains("receipt carried"),
            "{}",
            o.line
        );
        f.receipts = Some(Ok(vec![seen("r1", receipt())]));
        // A chain with nothing to check is not this rule's.
        f.generated_carry = Some(Ok(None));
        let Step::Done(o) = step(&f) else {
            panic!("no chain")
        };
        assert!(
            o.kind == Kind::Blocked && o.line.contains("no clean review receipt"),
            "{}",
            o.line
        );
        // An unresolved bot P0/P1 thread along the chain still blocks.
        let (mut f, ..) = generated_facts();
        f.threads = Some(BlockingThreads {
            bot: vec![("b".repeat(40), 1)].into_iter().collect(),
            ..BlockingThreads::default()
        });
        let Step::Done(o) = step(&f) else {
            panic!("threads")
        };
        assert!(
            o.kind == Kind::Blocked && o.line.contains("unresolved"),
            "{}",
            o.line
        );
    }

    #[test]
    fn same_patch_waits_for_every_platform_on_the_landing_tree() {
        let mut f = allowed();
        let mut rules = rules();
        assert!(rules.carry_same_patch);
        rules.verdicts = vec!["linux".into(), "mac".into()];
        let head = "a".repeat(40);
        let tree = "b".repeat(40);
        f.pr.head.clone_from(&head);
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        let list = FileList {
            files: vec!["code".into()],
            whole: true,
        };
        f.update_files = Some((list.clone(), list));
        let step = |f: &Facts, r: &GateRules| decide(f, REPO, &head, r, &Opts::default());
        assert_eq!(step(&f, &rules), Step::Need(Need::SamePatch));
        f.same_patch = Some(Ok(Some(carry::SamePatch {
            head: head.clone(),
            main: MAIN.into(),
            tree: tree.clone(),
            ancestors: vec![HEAD.into()],
            shared: "code".into(),
        })));
        assert_eq!(step(&f, &rules), Step::Need(Need::Verdicts));
        let pass =
            |t: &str| VerdictState::Pass(format!("{head} {MAIN} pass build lab r1 tree={t}"));
        for (terminal, failure) in [
            (
                VerdictState::Fail("failed".into()),
                GateFailure::BuildFailed,
            ),
            (
                VerdictState::NotRun("unavailable".into()),
                GateFailure::BuildNotRun,
            ),
        ] {
            for other in [
                VerdictState::Building("pending".into()),
                VerdictState::Missing(None),
                pass(&tree),
            ] {
                f.verdicts = Some(vec![
                    ("linux".into(), other),
                    ("mac".into(), terminal.clone()),
                ]);
                let Step::Done(out) = step(&f, &rules) else {
                    panic!("terminal verdict")
                };
                assert_eq!((out.kind(), out.failure), (Kind::Blocked, failure));
                assert!(!out.retry && !out.approved() && !out.waiting_for_verdict);
                assert!(out.line.contains(failure.reason()) && out.line.contains("mac"));
            }
        }
        for state in [
            VerdictState::Building("pending".into()),
            VerdictState::Missing(None),
            VerdictState::Fail("failed".into()),
            pass(HEAD),
            VerdictState::Pass("no tree".into()),
        ] {
            f.verdicts = Some(vec![("linux".into(), pass(&tree)), ("mac".into(), state)]);
            assert!(
                matches!(step(&f,&rules), Step::Done(o) if !o.approved() && !o.line.contains("receipt carried"))
            );
        }
        f.verdicts = Some(vec![
            ("linux".into(), pass(&tree)),
            ("mac".into(), pass(&tree)),
        ]);
        assert!(
            matches!(step(&f,&rules), Step::Merge(line) if line.contains(&format!(
            "receipt carried from {HEAD} over shared files code: same patch (hgl-ai#1794 E)")))
        );
        f.threads.as_mut().unwrap().bot.insert(HEAD.into(), 1);
        assert!(matches!(step(&f,&rules), Step::Done(o) if o.failure == GateFailure::Unresolved));
        f.threads.as_mut().unwrap().bot.clear();
        rules.carry_same_patch = false;
        assert!(matches!(step(&f,&rules), Step::Done(o) if !o.approved()));
    }

    #[test]
    fn carried_receipt_needs_head_checks() {
        let mut f = allowed();
        let head = "a".repeat(40);
        f.pr.head.clone_from(&head);
        f.parents = Some(vec![HEAD.into(), MAIN.into()]);
        f.update_files = Some((
            compare_files(&json("compare.json")).unwrap(),
            compare_files(&json("compare-docs.json")).unwrap(),
        ));
        let mut rules = settings().gate_rules(RECEIPT_CARRY_REPO);
        rules.verdicts.clear();
        rules.required_checks = vec!["lint".into()];
        let step =
            |f: &Facts, asked, opts: &Opts| decide(f, RECEIPT_CARRY_REPO, asked, &rules, opts);
        let normal = Opts::default();

        assert_eq!(step(&f, &head, &normal), Step::Need(Need::ReceiptCarry));
        f.receipt_carry = Some(Ok(None));
        assert!(matches!(
            step(&f, HEAD, &normal),
            Step::Done(o) if o.kind == Kind::Blocked && o.line.contains("no clean review receipt")
        ));

        f.receipt_carry = Some(Ok(Some(vec![HEAD.into()])));
        assert!(matches!(
            step(&f, &head, &normal),
            Step::Done(o) if o.kind == Kind::Wait && o.line.contains("required-checks-missing: lint")
                && !o.line.contains("receipt carried from")
        ));
        f.checks = Some(vec![run("lint", "completed", Some("success"))]);
        for asked in [head.as_str(), HEAD] {
            assert!(matches!(
                step(&f, asked, &normal),
                Step::Merge(l) if l.contains(&format!("receipt carried from {HEAD} (verified merge)"))
            ));
        }
        f.authors = Some(Ok(vec![Family::Gpt, Family::Claude]));
        assert!(matches!(
            step(&f, &head, &normal),
            Step::Done(o) if o.kind == Kind::Blocked && o.line.contains("no clean review receipt")
        ));
        f.authors = Some(Ok(vec![Family::Kimi]));

        f.parents = Some(vec![HEAD.into()]);
        assert!(matches!(
            step(&f, &head, &normal),
            Step::Done(o) if o.kind == Kind::Blocked && o.line.contains("no clean review receipt")
        ));
        let mut direct = receipt();
        direct.head.clone_from(&head);
        f.receipts = Some(Ok(vec![seen("r1", direct)]));
        assert!(matches!(
            step(&f, &head, &normal),
            Step::Merge(l) if l.contains("receipt r1/claude") && !l.contains("receipt carried from")
        ));
    }

    #[tokio::test]
    async fn only_open_bot_p0_and_p1_threads_at_the_head_block_a_clean_receipt() {
        let mut s = settings();
        let bot = s.review_bot.clone();
        let cases = [
            (bot.as_str(), "Bot", "P0", HEAD, false, false, 1),
            (bot.as_str(), "Bot", "P1", HEAD, false, false, 1),
            (bot.as_str(), "Bot", "P1", HEAD, true, false, 0),
            (bot.as_str(), "Bot", "P2", HEAD, false, false, 0),
            (bot.as_str(), "Bot", "P3", HEAD, false, false, 0),
            (bot.as_str(), "Bot", "P1", MAIN, false, false, 0),
            (bot.as_str(), "Bot", "P1", HEAD, false, true, 0),
            (bot.as_str(), "User", "P2", HEAD, false, false, 1),
            ("reviewer", "User", "P2", HEAD, false, true, 1),
        ];
        for (login, author_type, priority, original, resolved, disabled, blocked) in cases {
            s.review_bot = if disabled { String::new() } else { bot.clone() };
            let response = serde_json::json!({"data":{"repository":{"pullRequest":{"reviewThreads":{
                "pageInfo":{"hasNextPage":false},
                "nodes":[{"id":"PRRT_gate_1","isResolved":resolved,"comments":{"nodes":[{
                    "author":{"login":login,"__typename":author_type},
                    "body":format!("**<sub><sub>![{priority} Badge](https://img.shields.io/badge/{priority}-orange?style=flat)</sub></sub> A finding**"),
                    "originalCommit":{"oid":original},
                    "commit":{"oid":HEAD},
                }]}}]
            }}}}});
            let gh = FakeGh::default().on("reviewThreads", &response.to_string());
            check_thread(&gh, &s, blocked).await;
        }
    }

    #[tokio::test]
    async fn human_findings_block_even_at_the_bot_login_or_with_the_bot_disabled() {
        for disabled in [false, true] {
            let mut fx = gate_fixture(REPO);
            let login = if disabled {
                fx.s.review_bot.clear();
                "reviewer"
            } else {
                assert!(!fx.s.review_bot.is_empty());
                &fx.s.review_bot
            };
            fx.api.thread(7, login);
            fx.api.state().reviews[0].2["body"] = "**<sub><sub>![P2 Badge](https://img.shields.io/badge/P2-orange?style=flat)</sub></sub> A finding**".into();
            fx.run(check_thread(&fx.gh, &fx.s, 1)).await;
            fx.api.assert_read_only();
        }
    }

    async fn check_thread(gh: &impl Gh, s: &Settings, blocked: u64) {
        let mut f = allowed();
        assert_eq!(blocking_threads(gh, s, REPO, &f.pr).await.unwrap(), blocked);
        let threads = forge::for_repo(gh, s, REPO)
            .unwrap()
            .review_threads(REPO, f.pr.number)
            .await
            .unwrap();
        f.threads = Some(unresolved_threads(&threads, &s.review_bot));
        for train in [false, true] {
            let opts = Opts {
                train,
                ..Opts::default()
            };
            match decide(&f, REPO, HEAD, &rules(), &opts) {
                Step::Merge(_) if blocked == 0 => {}
                Step::Done(o) if blocked == 1 && o.kind == Kind::Blocked => {
                    assert!(o.line.contains("unresolved threads") && !o.approved());
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn plain_refusals() {
        let mut f = allowed();
        f.threads.as_mut().unwrap().other = 2;
        let o = outcome(&f, &rules(), &Opts::default());
        assert!(
            o.line.contains("unresolved 2") && o.line.contains("unresolved threads") && !o.retry,
            "{}",
            o.line
        );
        let mut f = allowed();
        f.pr.base = "release".into();
        blocked(&f, "base release");
        let mut f = allowed();
        f.pr.draft = true;
        blocked(&f, "draft");
    }

    /// hgl-ai#231, gate changes 1 and 2: `approved` once past the threads and the
    /// receipt; a conflicting pull request is approved and CONFLICT (position), not BLOCKED.
    #[test]
    fn approved_and_conflicting() {
        let o = |f: &Facts| outcome(f, &rules(), &Opts::default());
        // Before approval: not approved, whatever stops it.
        let mut f = allowed();
        f.threads.as_mut().unwrap().other = 1;
        assert!(!o(&f).approved(), "{}", o(&f).line);
        let mut f = allowed();
        f.receipts = Some(Ok(vec![]));
        let b = o(&f);
        assert!(b.kind == Kind::Blocked && !b.approved(), "{}", b.line);
        // A conflict with no receipt is refused for the receipt, not approved.
        f.pr.mergeable_state = "DIRTY".into();
        let b = o(&f);
        assert!(b.kind == Kind::Blocked && !b.approved(), "{}", b.line);
        // Approved and conflicting.
        let mut f = allowed();
        f.pr.mergeable_state = "DIRTY".into();
        let c = o(&f);
        assert_eq!(
            (c.kind, c.approved(), c.retry),
            (Kind::Conflict, true, false)
        );
        assert!(c.line.ends_with("conflicts CONFLICT"), "{}", c.line);
        assert!(c.line.contains("receipt r1/claude"), "{}", c.line);
        assert!(!c.satisfied());
        assert_eq!(c.to_json()["outcome"], "CONFLICT");
        assert_eq!(c.to_json()["approved"], true);
        // Approved and waiting on checks.
        let mut f = allowed();
        f.checks = Some(vec![run("lint", "in_progress", None)]);
        let w = o(&f);
        assert!(w.kind == Kind::Wait && w.approved(), "{}", w.line);
        // Behind with `--no-update`: approved and BEHIND.
        let mut f = allowed();
        f.behind = Some(1);
        f.mine = Some(FileList {
            files: vec!["Cargo.lock".into()],
            whole: true,
        });
        f.theirs = f.mine.clone();
        let b = outcome(
            &f,
            &rules(),
            &Opts {
                no_update: true,
                ..Opts::default()
            },
        );
        assert!(b.kind == Kind::Behind && b.approved(), "{}", b.line);
        // An outcome the gate did not decide is not approved.
        assert!(!Outcome::new(Kind::Hold, "x HOLD".into(), true, HEAD).approved());
    }

    #[test]
    fn checks_not_green() {
        let mut f = allowed();
        f.pr.mergeable_state = "UNSTABLE".into();
        f.checks = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::NeedApproved(Need::Checks)
        );
        f.checks = Some(vec![run("lint", "in_progress", None)]);
        let o = outcome(&f, &rules(), &Opts::default());
        assert_eq!(o.kind, Kind::Wait);
        assert!(o.retry);
        f.checks = Some(latest_checks(&[json("check-runs.json")]));
        let o = outcome(&f, &rules(), &Opts::default());
        assert_eq!(o.kind, Kind::Blocked);
        assert!(
            o.line.contains("checks failed: test (windows-latest)"),
            "{}",
            o.line
        );
        // Not computed yet (`UNKNOWN`, `mergeable` null): wait.
        f.pr.mergeable_state = "UNKNOWN".into();
        f.pr.mergeable = None;
        f.checks = Some(vec![]);
        let o = outcome(&f, &rules(), &Opts::default());
        assert!(
            o.kind == Kind::Wait && o.line.contains("mergeable not computed yet"),
            "{}",
            o.line
        );
    }

    #[test]
    fn behind_main() {
        let mut f = allowed();
        f.behind = Some(3);
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::NeedApproved(Need::CompareFiles)
        );
        // Main moved in files the pull request does not touch, and in no global path.
        f.mine = Some(FileList {
            files: vec!["crates/x/src/lib.rs".into()],
            whole: true,
        });
        f.theirs = Some(FileList {
            files: vec!["docs/y.md".into()],
            whole: true,
        });
        assert!(
            matches!(decide(&f, REPO, HEAD, &rules(), &Opts::default()), Step::Merge(l) if l.contains("behind-in-untouched-files-only"))
        );
        // In a global path: bring it up to date.
        f.theirs = Some(FileList {
            files: vec!["Cargo.lock".into()],
            whole: true,
        });
        match decide(&f, REPO, HEAD, &rules(), &Opts::default()) {
            Step::Update(l) => assert!(l.ends_with("main-moved-in: Cargo.lock"), "{l}"),
            s => panic!("{s:?}"),
        }
        // In a file it touches, or lists not known whole.
        f.theirs = Some(FileList {
            files: vec!["crates/x/src/lib.rs".into()],
            whole: true,
        });
        assert!(matches!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Update(_)
        ));
        f.theirs = Some(FileList {
            files: vec!["docs/y.md".into()],
            whole: false,
        });
        assert!(
            matches!(decide(&f, REPO, HEAD, &rules(), &Opts::default()), Step::Update(l) if l.contains("not known whole"))
        );
        // hgl-ai#231, gate change 3: `main` ahead only by merge commits of what the branch
        // holds (a whole, empty `theirs`) is not behind: no update-branch, no new head.
        f.theirs = Some(FileList {
            files: vec![],
            whole: true,
        });
        assert!(
            matches!(decide(&f, REPO, HEAD, &rules(), &Opts::default()), Step::Merge(l) if l.contains("behind-in-untouched-files-only")),
            "{:?}",
            decide(&f, REPO, HEAD, &rules(), &Opts::default())
        );
        // Empty and not known whole is still unknown.
        f.theirs = Some(FileList {
            files: vec![],
            whole: false,
        });
        assert!(matches!(
            decide(&f, REPO, HEAD, &rules(), &Opts::default()),
            Step::Update(_)
        ));
        f.theirs = Some(FileList {
            files: vec!["docs/y.md".into()],
            whole: false,
        });
        // `--no-update` says so instead.
        let o = outcome(
            &f,
            &rules(),
            &Opts {
                no_update: true,
                ..Opts::default()
            },
        );
        assert_eq!(o.kind, Kind::Behind);
        assert!(o.line.ends_with("BEHIND"));
        // A repository's own global paths count too.
        let r = settings().gate_rules("hgl-compiler");
        assert!(
            r.global_paths
                .iter()
                .any(|g| "spec/hgl_core".starts_with(g.as_str()))
        );
    }

    fn verdict(name: &str, pass: bool) -> VerdictResult {
        let v = format!("{HEAD} {MAIN} {}", if pass { "pass" } else { "fail" });
        (
            name.into(),
            if pass {
                VerdictState::Pass(v)
            } else {
                VerdictState::Fail(v)
            },
        )
    }

    #[tokio::test]
    async fn docs_only_skip_local_verdicts_in_gate_and_train() {
        use serde_json::json;
        let doc = json!({"filename": "docs/guide", "status": "modified"});
        let md = json!({"filename": "README.md", "status": "added"});
        let workflow = json!({"filename": ".github/workflows/ci.yml", "status": "modified"});
        let code = json!({"filename": "crates/gh/src/lib.rs", "status": "removed"});
        let moved =
            json!({"filename": "doc.md", "status": "renamed", "previous_filename": "src/lib.rs"});
        for (files, configured, skip) in [
            (vec![doc.clone(), md], true, true),
            (vec![workflow], true, true),
            (vec![doc.clone(), code], true, false),
            (vec![doc], false, false),
            (vec![moved], true, false),
            (vec![], true, false),
        ] {
            let mut s = settings();
            let mut config = s.gates["hgl-ai"].clone();
            if !configured {
                config.verdicts_skip_paths.clear();
            }
            s.gates.insert(REPO.into(), config);
            for train in [false, true] {
                let mut rules = s.gate_rules(REPO);
                let opts = Opts {
                    train,
                    ..Opts::default()
                };
                let mut f = allowed();
                f.pr_files = Some(pr_files(&files));
                f.verdict_base = train.then(|| "b".repeat(40));
                let base = f.verdict_base.as_deref().unwrap_or(MAIN);
                let mut fx = Fixture::new(&[REPO]);
                fx.s.gates.clone_from(&s.gates);
                fx.api.set(|r| {
                    r.main = base.into();
                    r.pull(7, HEAD);
                    for file in &files {
                        let path = file["filename"].as_str().unwrap();
                        if file["status"] != "added" {
                            r.file(
                                base,
                                file["previous_filename"].as_str().unwrap_or(path),
                                "before",
                            );
                        }
                        if file["status"] != "removed" {
                            r.file(
                                HEAD,
                                path,
                                if file["status"] == "renamed" {
                                    "before"
                                } else {
                                    "after"
                                },
                            );
                        }
                    }
                });
                let tree = format!("git/trees/{base}");
                fx.run(async {
                    let forge = forge::for_repo(&fx.gh, &fx.s, REPO).unwrap();
                    fill(
                        &forge,
                        &fx.s,
                        None,
                        REPO,
                        &mut f,
                        &mut rules,
                        Need::Verdicts,
                        None,
                        Requests::Train(None),
                        None,
                    )
                    .await
                    .unwrap();
                })
                .await;
                assert_eq!(
                    fx.api
                        .calls()
                        .iter()
                        .filter(|c| c.path.ends_with(&tree))
                        .count(),
                    usize::from(configured)
                );
                if !configured {
                    assert!(fx.api.calls().is_empty());
                }
                assert_eq!(rules.verdicts_skipped, skip);
                if !skip {
                    assert!(outcome(&f, &rules, &opts).waiting_for_verdict);
                    continue;
                }
                f.checks = Some(
                    ["lint", "test (ubuntu-latest)"]
                        .into_iter()
                        .map(|name| run(name, "completed", Some("success")))
                        .collect(),
                );
                assert!(
                    outcome(&f, &rules, &opts)
                        .line
                        .contains("required-checks-missing: web")
                );
                f.checks
                    .as_mut()
                    .unwrap()
                    .push(run("web", "completed", Some("success")));
                assert!(
                    matches!(decide(&f, REPO, HEAD, &rules, &opts), Step::Merge(line) if line.contains("local-verdicts-skipped:paths-only") && !line.contains("local-build-pass"))
                );
                f.receipts = Some(Ok(Vec::new()));
                assert_eq!(outcome(&f, &rules, &opts).kind, Kind::Blocked);
            }
        }
    }

    // GitHub's compare response alone can lose rename metadata or hit the file limit (#1782).
    #[tokio::test]
    async fn github_incomplete_comparisons_do_not_skip_verdicts() {
        use serde_json::json;
        let md = json!({"filename":"README.md","status":"added"});
        let incomplete = json!({"filename":"doc.md","status":"renamed"});
        for files in [
            vec![incomplete],
            vec![md; crate::forge::github::COMPARE_FILE_LIMIT],
        ] {
            let mut s = settings();
            let config = s.gates["hgl-ai"].clone();
            s.gates.insert(REPO.into(), config);
            for train in [false, true] {
                let mut rules = s.gate_rules(REPO);
                let opts = Opts {
                    train,
                    ..Opts::default()
                };
                let mut f = allowed();
                f.pr_files = Some(pr_files(&files));
                f.verdict_base = train.then(|| "b".repeat(40));
                let base = f.verdict_base.as_deref().unwrap_or(MAIN);
                let gh = FakeGh::default().on(
                    &format!("compare/{base}...{HEAD}?per_page=1"),
                    &json!({"files": files}).to_string(),
                );
                let forge = forge::for_repo(&gh, &s, REPO).unwrap();
                fill(
                    &forge,
                    &s,
                    None,
                    REPO,
                    &mut f,
                    &mut rules,
                    Need::Verdicts,
                    None,
                    Requests::Train(None),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(gh.calls().len(), 1);
                assert!(!rules.verdicts_skipped);
                assert!(outcome(&f, &rules, &opts).waiting_for_verdict);
            }
        }
    }

    #[test]
    fn train_distinguishes_not_run_from_a_failed_build_on_any_platform() {
        let rules = settings().gate_rules("hgl-ai");
        let mut facts = allowed();
        let opts = Opts {
            train: true,
            ..Default::default()
        };
        facts.verdicts = Some(vec![(
            "macos".into(),
            VerdictState::NotRun("unavailable".into()),
        )]);
        assert_eq!(
            outcome(&facts, &rules, &opts).failure,
            GateFailure::BuildNotRun
        );
        facts
            .verdicts
            .as_mut()
            .unwrap()
            .push(verdict("linux", false));
        assert_eq!(
            outcome(&facts, &rules, &opts).failure,
            GateFailure::BuildFailed
        );
    }

    #[test]
    fn hgl_ai_requires_macos_build_verdict() {
        let r = settings().gate_rules("hgl-ai");
        let mut f = allowed();
        f.verdicts = Some(vec![("macos".into(), VerdictState::Missing(None))]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(o.kind, Kind::Wait);
        assert!(
            o.line.contains("no-local-build-verdict (macos)"),
            "{}",
            o.line
        );
        f.verdicts = Some(vec![verdict("macos", false)]);
        assert_eq!(outcome(&f, &r, &Opts::default()).kind, Kind::Blocked);
        f.verdicts = Some(vec![verdict("macos", true)]);
        assert!(matches!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::Merge(line) if line.contains("local-build-pass-on-main")
        ));
    }

    #[test]
    fn local_verdicts_are_checked_by_name() {
        let mut r = settings().gate_rules("hgl-ai");
        r.verdicts = vec!["linux".into()];
        let mut f = allowed();
        // Equal count with the wrong name waits and names the missing required verdict.
        f.verdicts = Some(vec![verdict("macos", true)]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(
            (o.kind, o.retry, o.waiting_for_verdict),
            (Kind::Wait, true, true)
        );
        assert!(
            o.line.contains("no-local-build-verdict (linux) WAIT"),
            "{}",
            o.line
        );

        // Equal count with a duplicated name waits and names the uncovered required verdict.
        r.verdicts = vec!["linux".into(), "mac".into()];
        f.verdicts = Some(vec![verdict("linux", true), verdict("linux", true)]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(
            (o.kind, o.retry, o.waiting_for_verdict),
            (Kind::Wait, true, true)
        );
        assert!(
            o.line.contains("no-local-build-verdict (mac) WAIT"),
            "{}",
            o.line
        );

        // Missing entries with no VerdictState::Missing row still list all uncovered names,
        // alongside any pending details on present entries.
        r.verdicts = vec!["linux".into(), "mac".into(), "windows".into()];
        f.verdicts = Some(vec![
            verdict("linux", true),
            (
                "mac".into(),
                VerdictState::Building("asked 20261202-130000-abcdef of mac1".into()),
            ),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(
            (o.kind, o.retry, o.waiting_for_verdict),
            (Kind::Wait, true, true)
        );
        assert!(
            o.line.contains(
                "no-local-build-verdict (mac,windows) [mac: asked 20261202-130000-abcdef of mac1] WAIT"
            ),
            "{}",
            o.line
        );

        // A duplicate required name with a non-passing entry still waits instead of passing.
        r.verdicts = vec!["linux".into()];
        f.verdicts = Some(vec![
            verdict("linux", true),
            (
                "linux".into(),
                VerdictState::Missing(Some("for main 0b0b0b0b".into())),
            ),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(
            (o.kind, o.retry, o.waiting_for_verdict),
            (Kind::Wait, true, true)
        );
        assert!(
            o.line
                .contains("no-local-build-verdict (linux) [linux: for main 0b0b0b0b] WAIT"),
            "{}",
            o.line
        );

        // A failing required verdict stays blocked even when another required name is missing
        // or the failing name also has a passing entry.
        r.verdicts = vec!["linux".into(), "mac".into()];
        for verdicts in [
            vec![verdict("linux", false), verdict("mac", true)],
            vec![verdict("linux", false)],
            vec![
                verdict("linux", true),
                verdict("linux", false),
                verdict("mac", true),
            ],
        ] {
            f.verdicts = Some(verdicts);
            let o = outcome(&f, &r, &Opts::default());
            assert_eq!((o.kind, o.retry), (Kind::Blocked, false), "{}", o.line);
            assert!(o.line.contains("local build failed"), "{}", o.line);
            let train = outcome(
                &f,
                &r,
                &Opts {
                    train: true,
                    ..Opts::default()
                },
            );
            assert_eq!(
                (train.kind, train.failure),
                (Kind::Blocked, GateFailure::BuildFailed),
                "{}",
                train.line
            );
        }

        // Empty verdicts list names every missing configured verdict.
        f.verdicts = Some(vec![]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(
            (o.kind, o.retry, o.waiting_for_verdict),
            (Kind::Wait, true, true)
        );
        assert!(
            o.line.contains("no-local-build-verdict (linux,mac) WAIT"),
            "{}",
            o.line
        );

        // Passing verdicts for every required name satisfy the gate regardless of order.
        f.verdicts = Some(vec![verdict("mac", true), verdict("linux", true)]);
        assert!(matches!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::Merge(line) if line.contains("local-build-pass-on-main")
        ));
    }

    #[test]
    fn hosted_checks_are_advisory_only_after_all_local_verdicts_pass() {
        use hgl_ai_config::github::HostedChecks;

        let mut rules = settings().gate_rules("hgl-ai");
        rules.verdicts.push("linux".into());
        rules.required_checks = vec!["lint".into()];
        let mut facts = allowed();
        for train in [false, true] {
            let opts = Opts {
                train,
                ..Default::default()
            };
            for (check, required) in [
                (run("lint", "completed", Some("failure")), Kind::Blocked),
                (run("lint", "queued", None), Kind::Wait),
            ] {
                facts.checks = Some(vec![check]);
                facts.verdicts = Some(vec![
                    verdict("macos", true),
                    ("linux".into(), VerdictState::Missing(None)),
                ]);
                let o = outcome(&facts, &rules, &opts);
                assert_eq!(o.kind(), Kind::Wait);
                assert!(o.waiting_for_verdict, "{}", o.line);

                facts.verdicts = Some(vec![verdict("macos", true), verdict("linux", true)]);
                assert!(matches!(
                    decide(&facts, REPO, HEAD, &rules, &opts),
                    Step::Merge(_)
                ));
                facts.pr.mergeable = Some(false);
                assert_eq!(outcome(&facts, &rules, &opts).kind(), Kind::Wait);
                facts.pr.mergeable = Some(true);

                let mut strict = rules.clone();
                strict.hosted = HostedChecks::Required;
                assert_eq!(outcome(&facts, &strict, &opts).kind(), required);
                strict.hosted = HostedChecks::Advisory;
                strict.verdicts.clear();
                assert_eq!(outcome(&facts, &strict, &opts).kind(), required);
            }
        }
    }

    #[test]
    fn local_build_verdicts() {
        let r = settings().gate_rules("hgl-compiler");
        let mut f = allowed();
        f.pr.mergeable_state = "BLOCKED".into();
        f.behind = Some(4);
        f.checks = None;
        assert_eq!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::NeedApproved(Need::Verdicts)
        );
        f.verdicts = Some(vec![
            verdict("linux", true),
            ("mac".into(), VerdictState::Missing(None)),
            verdict("windows", true),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert_eq!(o.kind, Kind::Wait);
        assert!(
            o.line.contains("no-local-build-verdict (mac)"),
            "{}",
            o.line
        );
        // Asked for, or being built: wait, saying where.
        f.verdicts = Some(vec![
            verdict("linux", true),
            (
                "mac".into(),
                VerdictState::Building("asked 20261127-083000-3fa9c1 of mac1".into()),
            ),
            (
                "windows".into(),
                VerdictState::Missing(Some("for main 0b0b0b0b".into())),
            ),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert!(o.kind == Kind::Wait && o.retry, "{}", o.line);
        assert!(
            o.line.contains(
                "no-local-build-verdict (mac,windows) [mac: asked 20261127-083000-3fa9c1 of mac1; windows: for main 0b0b0b0b] WAIT"
            ),
            "{}",
            o.line
        );
        // A gate build that did not judge the code stops the landing: nothing to wait for.
        f.verdicts = Some(vec![
            verdict("linux", true),
            (
                "mac".into(),
                VerdictState::NotRun("20261127-083000-3fa9c1 on mac1: no recipe".into()),
            ),
            verdict("windows", true),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert!(
            o.kind == Kind::Blocked
                && !o.retry
                && o.line
                    .contains("local build not run: mac 20261127-083000-3fa9c1 on mac1: no recipe"),
            "{}",
            o.line
        );
        f.verdicts = Some(vec![
            verdict("linux", true),
            verdict("mac", false),
            verdict("windows", true),
        ]);
        let o = outcome(&f, &r, &Opts::default());
        assert!(
            o.kind == Kind::Blocked && o.line.contains("local build failed"),
            "{}",
            o.line
        );
        f.verdicts = Some(vec![
            verdict("linux", true),
            verdict("mac", true),
            verdict("windows", true),
        ]);
        assert_eq!(
            decide(&f, REPO, HEAD, &r, &Opts::default()),
            Step::NeedApproved(Need::Checks)
        );
        f.checks = Some(latest_checks(&[json("check-runs.json")]));
        let o = outcome(&f, &r, &Opts::default());
        assert!(
            o.line
                .contains("local build passed but hosted checks failed: test (windows-latest)"),
            "{}",
            o.line
        );
        let wait = |f: &Facts, word: &str| {
            let o = outcome(f, &r, &Opts::default());
            assert_eq!((o.kind, o.retry), (Kind::Wait, true), "{}", o.line);
            assert!(o.line.contains(word), "{word}: {}", o.line);
        };
        // All three pass and a GitHub check is still queued or running: wait for it (#60).
        for status in ["queued", "in_progress"] {
            let mut c = compiler_green();
            c[1] = run("test (ubuntu-latest)", status, None);
            f.checks = Some(c);
            wait(&f, "checks-not-done: test (ubuntu-latest)");
        }
        // A fast check passed before the required ones exist: wait for them.
        f.checks = Some(compiler_green()[..1].to_vec());
        wait(
            &f,
            "required-checks-missing: test (ubuntu-latest),cpp (plain",
        );
        // GitHub's own `CLEAN` does not override the wait.
        let mut clean = f.clone();
        clean.pr.mergeable_state = "CLEAN".into();
        let mut c = compiler_green();
        c[0] = run("lint", "queued", None);
        clean.checks = Some(c);
        wait(&clean, "checks-not-done: lint");
        // Every check passed, but not `mergeable` (or not known yet): wait (r1, major 2).
        for m in [None, Some(false)] {
            let mut g = f.clone();
            g.checks = Some(compiler_green());
            g.pr.mergeable = m;
            wait(&g, "mergeable");
        }
        // Every check done and passed: merged without an update.
        let mut c = compiler_green();
        c.push(run("docs", "completed", Some("skipped")));
        f.checks = Some(c);
        match decide(&f, REPO, HEAD, &r, &Opts::default()) {
            Step::Merge(l) => assert!(
                l.contains(&format!("local-build-pass-on-main-{}", short(MAIN)))
                    && l.ends_with("checks 7/7 passed"),
                "{l}"
            ),
            s => panic!("{s:?}"),
        }
    }

    /// hgl-compiler's required checks, each passed.
    fn compiler_green() -> Vec<CheckRun> {
        settings()
            .gate_rules("hgl-compiler")
            .required_checks
            .iter()
            .map(|n| run(n, "completed", Some("success")))
            .collect()
    }

    fn run(name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
        CheckRun {
            id: 1,
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(String::from),
            commit_status: false,
        }
    }

    /// ROLE-20 (r1 on #50, the blocker): the checks gate a merge, not `mergeable_state`.
    #[test]
    fn required_checks_and_commit_statuses() {
        let mut f = allowed();
        // Every pull request is `BLOCKED` under `merge_by_admin`.
        f.pr.mergeable_state = "BLOCKED".into();
        f.checks = None;
        let opts = Opts::default();
        assert_eq!(
            decide(&f, REPO, HEAD, &rules(), &opts),
            Step::NeedApproved(Need::Checks)
        );
        // None required and none present (hgl_spec, hgl_core): merged on `mergeable`.
        f.checks = Some(vec![]);
        assert!(matches!(
            decide(&f, REPO, HEAD, &rules(), &opts),
            Step::Merge(_)
        ));
        let required = |names: &[&str]| GateRules {
            required_checks: names.iter().map(|n| n.to_string()).collect(),
            ..rules()
        };
        let r = required(&["lint", "test"]);
        let wait = |f: &Facts, r: &GateRules, word: &str| {
            let o = outcome(f, r, &opts);
            assert_eq!((o.kind, o.retry), (Kind::Wait, true), "{}", o.line);
            assert!(o.line.contains(word), "{word}: {}", o.line);
        };
        // A fast check passed before a required one exists: wait for it.
        f.checks = Some(vec![run("lint", "completed", Some("success"))]);
        wait(&f, &r, "required-checks-missing: test");
        f.checks = Some(vec![
            run("lint", "completed", Some("success")),
            run("test", "in_progress", None),
        ]);
        wait(&f, &r, "checks-not-done: test");
        let green = vec![
            run("lint", "completed", Some("success")),
            run("test", "completed", Some("success")),
        ];
        f.checks = Some(green.clone());
        assert!(
            matches!(decide(&f, REPO, HEAD, &r, &opts), Step::Merge(l) if l.ends_with("checks 2/2 passed"))
        );
        // A check present but not required still has to finish and pass.
        let mut c = green.clone();
        c.push(run("extra", "queued", None));
        f.checks = Some(c);
        wait(&f, &r, "checks-not-done: extra");
        let mut c = green.clone();
        c.push(run("extra", "completed", Some("failure")));
        f.checks = Some(c);
        assert_eq!(outcome(&f, &r, &opts).kind, Kind::Blocked);
        // Not `mergeable`, or not known yet: wait, however green.
        for m in [None, Some(false)] {
            let mut g = f.clone();
            g.checks = Some(green.clone());
            g.pr.mergeable = m;
            wait(&g, &r, "mergeable");
        }
        // A commit status (readthedocs) is a check like the others.
        let r = required(&["docs/readthedocs.org:hgl-project"]);
        let status = |state: &str| {
            commit_statuses(&serde_json::json!({"state": state, "statuses": [
                {"id": 9, "context": "docs/readthedocs.org:hgl-project", "state": state}
            ]}))
        };
        f.checks = Some(vec![]);
        wait(
            &f,
            &r,
            "required-checks-missing: docs/readthedocs.org:hgl-project",
        );
        f.checks = Some(status("pending"));
        wait(&f, &r, "checks-not-done: docs/readthedocs.org:hgl-project");
        f.checks = Some(status("success"));
        assert!(matches!(decide(&f, REPO, HEAD, &r, &opts), Step::Merge(_)));
        for bad in ["failure", "error"] {
            f.checks = Some(status(bad));
            assert_eq!(outcome(&f, &r, &opts).kind, Kind::Blocked, "{bad}");
        }
    }

    #[tokio::test]
    async fn evaluate_reads_check_runs_and_commit_statuses() {
        let mut fx = gate_fixture(REPO);
        fx.s.gates.insert(
            REPO.into(),
            hgl_ai_config::github::RepoGate {
                checks: vec!["docs/readthedocs.org:hgl-project".into()],
                review_receipt: false,
                ..Default::default()
            },
        );
        fx.api.state().statuses.insert(HEAD.into(),vec![serde_json::json!({"id":1,"context":"docs/readthedocs.org:hgl-project","status":"pending"})]);
        let o = check_gate(&fx, None, REPO, HEAD, &Opts::default(), false)
            .await
            .unwrap();
        fx.api.assert_read_only();
        assert_eq!(o.kind, Kind::Wait, "{}", o.line);
        assert!(
            o.line
                .contains("checks-not-done: docs/readthedocs.org:hgl-project"),
            "{}",
            o.line
        );
        assert!(
            fx.api
                .calls()
                .iter()
                .any(|c| c.path.ends_with(&format!("commits/{HEAD}/status")))
        );
    }

    #[test]
    fn relaxed_paths() {
        let r = settings().gate_rules("hgl-compiler");
        let mut f = allowed();
        f.verdicts = Some(vec![]);
        let r = GateRules {
            verdicts: vec![],
            ..r
        };
        f.pr.mergeable_state = "BLOCKED".into();
        let inside = vec![forge::ChangedPath {
            previous_path: None,
            path: "runtime/cpp/x.cpp".into(),
            status: "modified".into(),
        }];
        f.comparison = Some(inside.clone());
        // Required and `relax_required` checks passed; the optional macOS and Windows runs
        // still going.
        let mut checks = compiler_green();
        checks.push(run("test (macos-latest)", "in_progress", None));
        checks.push(run("test (windows-latest)", "queued", None));
        f.checks = Some(checks.clone());
        assert!(
            matches!(decide(&f, REPO, HEAD, &r, &Opts::default()), Step::Merge(l) if l.contains("relaxed-paths-only")),
            "{:?}",
            decide(&f, REPO, HEAD, &r, &Opts::default())
        );
        let wait = |f: &Facts, word: &str| {
            let o = outcome(f, &r, &Opts::default());
            assert_eq!(o.kind, Kind::Wait, "{}", o.line);
            assert!(o.line.contains(word), "{word}: {}", o.line);
        };
        // An optional check that failed blocks.
        let mut c = checks.clone();
        let n = c.len();
        c[n - 2].status = "completed".into();
        c[n - 2].conclusion = Some("failure".into());
        f.checks = Some(c);
        assert_eq!(outcome(&f, &r, &Opts::default()).kind, Kind::Blocked);
        // A check neither required nor optional is waited for (r1, major 3).
        let mut c = checks.clone();
        c.push(run("extra", "in_progress", None));
        f.checks = Some(c);
        wait(&f, "checks-not-done: extra");
        // A required check still running prevents relaxation and is itself waited for.
        let mut c = checks.clone();
        let required = c.iter_mut().find(|c| c.name == "cpp (plain, sdk)").unwrap();
        required.status = "in_progress".into();
        required.conclusion = None;
        f.checks = Some(c);
        wait(&f, "checks-not-done: cpp (plain, sdk)");
        // A missing default relaxation check is also a missing required check.
        f.checks = Some(
            checks
                .iter()
                .filter(|c| c.name != "cpp (plain, sdk)")
                .cloned()
                .collect(),
        );
        wait(&f, "required-checks-missing: cpp (plain, sdk)");
        // An extra relaxation prerequisite can be missing without being required.
        f.checks = Some(checks.clone());
        let mut extra = r.clone();
        extra.relax_required.push("extra prerequisite".into());
        let o = outcome(&f, &extra, &Opts::default());
        assert_eq!(o.kind, Kind::Wait, "{}", o.line);
        assert!(
            o.line.contains("checks-not-done: test (macos-latest)"),
            "{}",
            o.line
        );
        // A file outside, or no files at all (r1, major 3): no relaxation.
        f.checks = Some(checks.clone());
        f.comparison = Some(vec![forge::ChangedPath {
            previous_path: None,
            path: "crates/hgl_types/src/lib.rs".into(),
            status: "modified".into(),
        }]);
        wait(&f, "checks-not-done: test (macos-latest)");
        f.comparison = Some(vec![]);
        wait(&f, "checks-not-done: test (macos-latest)");
        // Relaxed, but not `mergeable`: wait.
        f.comparison = Some(inside);
        f.pr.mergeable = Some(false);
        wait(&f, "mergeable false");
    }

    #[test]
    fn hygiene() {
        let mut f = allowed();
        f.pr_files = Some(vec![
            PrFile {
                name: "src/__pycache__/a.pyc".into(),
                status: "added".into(),
            },
            PrFile {
                name: "old.log".into(),
                status: "removed".into(),
            },
        ]);
        let o = outcome(&f, &rules(), &Opts::default());
        assert!(
            o.line.contains("hygiene: files [src/__pycache__/a.pyc]")
                && !o.line.contains("old.log"),
            "{}",
            o.line
        );
        let mut f = allowed();
        // Built here, so that this repository's own diff holds no such line.
        let (home, users) = (["/", "home"].concat(), ["/", "Users"].concat());
        f.diff = Some(Ok(format!(
            "+++ b{home}/x\n+let p = \"{home}/alice/x\";\n+let q = \"{users}/Bob\";\n-{home}/old\n"
        )));
        let o = outcome(&f, &rules(), &Opts::default());
        assert!(o.line.contains("lines-with-local-path 2"), "{}", o.line);
        let read = Opts {
            hygiene_read: true,
            ..Opts::default()
        };
        assert!(
            matches!(decide(&f, REPO, HEAD, &rules(), &read), Step::Merge(l) if l.contains("hygiene-lines-read:2"))
        );
        f.diff = Some(Err("HTTP 406: diff too large".into()));
        blocked(&f, "diff not readable");
        // The default patterns do not match their own text.
        let own =
            "+    hygiene_lines = [\"/home/[a-z]\", \"/tmp/claude[-]\", \"/Users/[A-Za-z]\"]\n";
        assert_eq!(lines_matching(own, &rules().hygiene_lines), 0);
    }

    const MERGED_ASYNC: &str = "{\"status\":\"merged\",\"details\":{\"message\":\"m\"}}";

    /// hgl-ai#123, part 1, `gate::evaluate`: the read after the merge request shows the
    /// pull request merged at another head (someone merged it meanwhile): not this
    /// landing's merge, BLOCKED with no merge commit taken.
    #[tokio::test]
    async fn a_merge_read_back_at_another_head_is_not_this_landing() {
        let s = without_receipts(settings(), &[REPO]);
        let other = fixture("pr-merged.json").replace(HEAD, &"b".repeat(40));
        let gh = fake()
            .once("pulls/7", &fixture("pr-open.json"))
            .on("pulls/7", &other);
        let o = read_then_evaluate(
            &gh,
            &s,
            None,
            REPO,
            7,
            HEAD,
            &Opts::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
        assert!(
            o.line.contains("merged at bbbbbbbb into main"),
            "{}",
            o.line
        );
        assert!(o.landed_merge().is_none() && o.merge_commit.is_none());
    }

    /// The pull request read as the landing's entry read takes it, then the gate on it.
    #[allow(clippy::too_many_arguments)]
    async fn read_then_evaluate<G: Gh>(
        gh: &G,
        s: &Settings,
        bus: Option<&Bus>,
        repo: &str,
        number: u64,
        asked: &str,
        opts: &Opts,
        act: bool,
        lock: Option<&LandLock>,
        builds: Option<&GateBuilds>,
    ) -> Result<Outcome> {
        hgl_ai_proto::check_head(asked)?;
        let pr = fetch_pr(gh, s, repo, number).await?;
        evaluate(gh, s, bus, repo, number, asked, pr, opts, act, lock, builds).await
    }

    pub(super) fn fake() -> FakeGh {
        FakeGh::default()
            .approved_landing("hhenson/alpha", HEAD, "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a", &fixture("pr-open.json"))
            .on("pulls/7/merge-async", MERGED_ASYNC)
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
            .on("issues/7/comments", &fixture("comments-clean.json"))
            .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
            .on("git/ref/heads/main", &format!("{{\"object\":{{\"sha\":\"{MAIN}\"}}}}"))
            .on("check-runs", "{\"total_count\":0,\"check_runs\":[]}")
            .on("/status?per_page", "{\"total_count\":0,\"statuses\":[]}")
            .on("graphql", "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":false},\"nodes\":[{\"id\":\"PRRT_gate_2\",\"isResolved\":true}]}}}}}")
    }

    #[tokio::test]
    async fn delegated_gate_refuses_moved_head_or_main_before_writes() {
        let other = "b".repeat(40);
        for (asked, pinned) in [(other.as_str(), MAIN), (HEAD, other.as_str())] {
            let fx = tier_fixture("docs/help.md", &["tier-1"], false);
            let opts = Opts {
                pinned_main: Some(pinned.as_bytes().try_into().unwrap()),
                ..Opts::default()
            };
            let outcome = check_gate(&fx, None, tier::LANDING_REPO, asked, &opts, true)
                .await
                .unwrap();
            assert_eq!(outcome.kind(), Kind::Blocked, "{}", outcome.line);
            assert!(
                outcome.line.contains("helper target changed"),
                "{}",
                outcome.line
            );
            fx.api.assert_read_only();
        }
    }

    #[tokio::test]
    async fn tier_gate_requires_the_label_and_receipts_at_every_tier() {
        let repo = tier::LANDING_REPO;
        for (labels, path, issue_risk, want) in [
            (&[][..], "docs/help.md", false, "missing tier label"),
            (
                &["tier-1"][..],
                "docs/help.md",
                false,
                "authors' families not read",
            ),
            (
                &["tier-1"][..],
                "src/feature.rs",
                false,
                "below computed tier-2",
            ),
            (
                &["tier-1"][..],
                "crates/gh/src/gate.rs",
                false,
                "below computed tier-3",
            ),
            (
                &["tier-1", "risk-high"][..],
                "docs/help.md",
                false,
                "below computed tier-3",
            ),
            (
                &["tier-1"][..],
                "docs/help.md",
                true,
                "below computed tier-3",
            ),
            (
                &["tier-1", "tier-2"][..],
                "docs/help.md",
                false,
                "authors' families not read",
            ),
            (
                &["tier-3"][..],
                "docs/help.md",
                false,
                "authors' families not read",
            ),
        ] {
            let fx = tier_fixture(path, labels, issue_risk);
            let outcome = check_gate(&fx, None, repo, HEAD, &Opts::default(), false)
                .await
                .unwrap();
            fx.api.assert_read_only();
            assert_eq!(outcome.kind(), Kind::Blocked, "{}", outcome.line);
            assert!(outcome.line.contains(want), "{}", outcome.line);
        }
    }

    fn gate_fixture(repo: &str) -> Fixture {
        let fx = Fixture::new(&[repo]);
        fx.api.set(|r| r.gate_pull());
        fx
    }
    async fn check_gate(
        fx: &Fixture,
        bus: Option<&Bus>,
        repo: &str,
        asked: &str,
        opts: &Opts,
        act: bool,
    ) -> Result<Outcome> {
        fx.run(Box::pin(read_then_evaluate(
            &fx.gh, &fx.s, bus, repo, 7, asked, opts, act, None, None,
        )))
        .await
    }
    fn tier_fixture(file: &str, labels: &[&str], issue_risk: bool) -> Fixture {
        let fx = gate_fixture(tier::LANDING_REPO);
        fx.api.set(|r| {
            r.closes(7, 980);
            r.set_labels(7, labels);
            if issue_risk {
                r.set_labels(980, &["risk-high"]);
            }
            r.change_file(7, file, "", "after");
        });
        fx
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn tier_gate_refuses_a_push_moved_main_or_relabel_before_the_merge() {
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let repo = tier::LANDING_REPO;
        for (change, kind) in [
            ("head", Kind::Wait),
            ("label", Kind::Blocked),
            ("main", Kind::Wait),
        ] {
            let mut fx = tier_fixture("docs/help.md", &["tier-1"], false);
            let gate = fx.s.gates.get_mut(repo).unwrap();
            gate.review_receipt = false;
            gate.checks.clear();
            gate.relax_required.clear();
            // Change state after the initial assessment, before the pre-write recheck.
            fx.api
                .change_on_read("issues/7/timeline", 1, move |r| match change {
                    "head" => {
                        r.commit(&"b".repeat(40), HEAD);
                        r.pulls.get_mut(&7).unwrap().head = "b".repeat(40);
                    }
                    "label" => r.set_labels(7, &["tier-1", "risk-high"]),
                    _ => {
                        r.commit(&"b".repeat(40), MAIN);
                        r.main = "b".repeat(40);
                    }
                });
            let outcome = check_gate(&fx, Some(&bus), repo, HEAD, &Opts::default(), true)
                .await
                .unwrap();
            assert_eq!(outcome.kind(), kind, "{}", outcome.line);
            assert_eq!(outcome.retry, kind == Kind::Wait);
            assert!(
                outcome.line.contains("after the gate read"),
                "{}",
                outcome.line
            );
            fx.api.assert_read_only();
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_lagging_pr_base_uses_current_main_for_tier_and_can_update() {
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let repo = tier::LANDING_REPO;
        let mut fx = tier_fixture("docs/help.md", &["tier-1"], false);
        let gate = fx.s.gates.get_mut(repo).unwrap();
        gate.review_receipt = false;
        gate.verdicts.clear();
        let lag = "b".repeat(40);
        fx.api.set(|r| {
            r.commit(HEAD, &lag);
            r.commit(MAIN, &lag);
            let old = r.trees.remove(MAIN).unwrap();
            r.trees.insert(lag.clone(), old);
            r.file(MAIN, "docs/help.md", "main");
            r.pulls.get_mut(&7).unwrap().base = Some(lag);
        });
        let out = check_gate(&fx, Some(&bus), repo, HEAD, &Opts::default(), true)
            .await
            .unwrap();
        assert_eq!(out.kind(), Kind::Updated, "{}", out.line);
        let calls = fx.api.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.path.ends_with("/pulls/7/files"))
                .count(),
            2
        );
        assert!(
            calls
                .iter()
                .filter(|c| c.url.contains(&format!("sha={HEAD}&not={MAIN}")))
                .count()
                >= 2
        );
        assert_update(&fx);
    }

    #[tokio::test]
    async fn a_lagging_pr_base_refuses_tier_counts_for_a_different_merge_base() {
        let repo = tier::LANDING_REPO;
        let mut fx = tier_fixture("docs/help.md", &["tier-1"], false);
        fx.s = without_receipts(fx.s, &[repo]);
        fx.s.gates.get_mut(repo).unwrap().verdicts.clear();
        // HEAD already contains MAIN. The advertised diff still starts at its parent.
        fx.api.set(|r| {
            let cached = "b".repeat(40);
            r.commit(MAIN, &cached);
            r.pulls.get_mut(&7).unwrap().base = Some(cached);
        });
        let err = check_gate(&fx, None, repo, HEAD, &Opts::default(), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("could not verify the landing tier"),
            "{err}"
        );
        fx.api.assert_read_only();
        assert!(
            !fx.api
                .calls()
                .iter()
                .any(|c| c.path.ends_with("/pulls/7/files"))
        );
    }

    // GitHub can count a live comparison independently and pin the update PUT (#1782).
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn github_lagging_base_compares_one_live_file_and_pins_the_update() {
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let mut s = without_receipts(settings(), &[tier::LANDING_REPO]);
        let repo = tier::LANDING_REPO;
        s.gates.get_mut(repo).unwrap().verdicts.clear();
        let mut pr = crate::testutil::tiered_pr(&s, HEAD, &"b".repeat(40), &["tier-1"]);
        pr["changed_files"] = 2.into();
        let full = s.full(repo);
        let gh = FakeGh::default()
            .on(&format!("compare/{MAIN}...{HEAD}"), r#"{"files":[{"filename":"docs/help.md","status":"modified","additions":1,"deletions":0}]}"#)
            .on(&format!("compare/{HEAD}...{MAIN}"), r#"{"ahead_by":1,"files":[{"filename":"docs/help.md"}]}"#)
            .on("update-branch", "{}")
            .on("closingIssuesReferences", &serde_json::json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":980,"repository":{"nameWithOwner":full}}]}}}}}).to_string())
            .on("/events?per_page=100", "[]")
            .on("issues/7/comments", &fixture("comments-clean.json"))
            .on("issues/7", &serde_json::json!({"number": 7, "labels": [], "pull_request": {}, "repository_url": format!("https://api.github.com/repos/{full}")}).to_string())
            .on("issues/980", &serde_json::json!({"number": 980, "labels": [], "repository_url": format!("https://api.github.com/repos/{full}")}).to_string());
        gh.rules
            .lock()
            .unwrap()
            .extend(fake().rules.into_inner().unwrap());
        let gh = gh.on("pulls/7", &pr.to_string());
        let out = read_then_evaluate(
            &gh,
            &s,
            Some(&bus),
            repo,
            7,
            HEAD,
            &Opts::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.kind(), Kind::Updated, "{}", out.line);
        let calls = gh.calls();
        let tier_compare = format!("compare/{MAIN}...{HEAD}?per_page=1");
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.contains(&tier_compare))
                .count(),
            2
        );
        let expected_head = format!("expected_head_sha={HEAD}");
        assert!(calls.iter().any(|call| call.contains("-X PUT")
            && call.contains("update-branch")
            && call.contains(&expected_head)));
    }

    #[test]
    fn tier_one_requires_an_independent_receipt_and_blocks_findings_at_the_head() {
        let repo = tier::LANDING_REPO;
        let mut rules = settings().gate_rules(repo);
        rules.required_checks.clear();
        rules.verdicts.clear();
        let mut clean = receipt();
        clean.repo = repo.into();
        let mut findings = clean.clone();
        findings.verdict = Verdict::Findings;
        for train in [false, true] {
            let opts = Opts {
                train,
                ..Opts::default()
            };
            let mut f = allowed();
            f.tier = Some(LandingTier::Labeled(1));
            f.receipts = None;
            assert!(matches!(
                decide(&f, repo, HEAD, &rules, &opts),
                Step::Need(Need::Receipts)
            ));
            f.receipts = Some(Ok(vec![seen("r1", findings.clone())]));
            assert!(
                matches!(decide(&f, repo, HEAD, &rules, &opts), Step::Done(out) if out.kind() == Kind::Blocked && !out.retry && out.line.contains("receipts at the head have findings"))
            );
            let mut stale = findings.clone();
            stale.head = "b".repeat(40);
            f.receipts = Some(Ok(vec![seen("r1", stale), seen("foreign", clean.clone())]));
            assert!(
                matches!(decide(&f, repo, HEAD, &rules, &opts), Step::Done(out) if out.kind() == Kind::Blocked && out.retry)
            );
            f.receipts = Some(Ok(vec![
                seen("r1", findings.clone()),
                seen("r1", clean.clone()),
            ]));
            assert!(matches!(
                decide(&f, repo, HEAD, &rules, &opts),
                Step::Merge(_)
            ));
        }
    }

    #[tokio::test]
    async fn tier_gate_does_not_echo_untrusted_diagnostics_or_accept_a_foreign_review() {
        let repo = tier::LANDING_REPO;
        let marker = "private-marker";
        let make = || {
            let mut fx = tier_fixture("docs/help.md", &["tier-1"], false);
            fx.s.gates.get_mut(repo).unwrap().checks.clear();
            fx.api.set(|r| {
                let p = r.pulls.get_mut(&7).unwrap();
                p.title = marker.into();
                p.branch = Some(format!("{marker}\nforged output"));
            });
            fx
        };
        let fx = make();
        let comments = fixture("comments-clean.json")
            .replace("chatgpt-codex-connector[bot]", "foreign")
            .replace("Didn't find", &format!("{marker} Didn't find"));
        fx.api.state().issue(7).comments = serde_json::from_str(&comments).unwrap();
        let opts = Opts::default();
        let out = check_gate(&fx, None, repo, HEAD, &opts, true)
            .await
            .unwrap();
        assert!(
            out.line.contains("authors' families not read"),
            "{}",
            out.line
        );
        assert!(!out.line.contains(marker));
        fx.api.assert_read_only();
        for endpoint in ["issues/980/timeline", "issues/7/timeline"] {
            let fx = make();
            fx.api.on(
                Method::Get,
                endpoint,
                1,
                Hook::Fail(Reply::new(500, format!("{marker}\n{}", "x".repeat(4096)))),
            );
            let error = check_gate(&fx, None, repo, HEAD, &opts, true)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "could not verify the landing tier at the current head and main"
            );
            fx.api.assert_read_only();
        }
    }

    #[tokio::test]
    async fn evaluate_acts_only_when_asked() {
        let mut fx = gate_fixture(REPO);
        fx.s = without_receipts(fx.s, &[REPO]);
        let opts = Opts::default();
        let o = check_gate(&fx, None, REPO, HEAD, &opts, false)
            .await
            .unwrap();
        assert_eq!(o.kind, Kind::WouldMerge, "{}", o.line);
        fx.api.assert_read_only();
        fx.api.state().pulls.get_mut(&7).unwrap().merged = Some("c".repeat(40));
        assert_eq!(
            check_gate(&fx, None, REPO, HEAD, &opts, true)
                .await
                .unwrap()
                .kind,
            Kind::Blocked
        );
        let before = fx.api.calls().len();
        assert!(
            check_gate(&fx, None, REPO, "1f461fa7", &opts, true)
                .await
                .is_err()
        );
        assert_eq!(fx.api.calls().len(), before);
        fx.api.assert_read_only();
    }

    #[tokio::test]
    async fn github_acting_sends_one_pinned_merge_async_request() {
        let s = without_receipts(settings(), &[REPO]);
        // Acting: merged at the head, and the merge commit read back.
        let gh = fake()
            .once("pulls/7", &fixture("pr-open.json"))
            .on("pulls/7", &fixture("pr-merged.json"));
        let o = read_then_evaluate(
            &gh,
            &s,
            None,
            REPO,
            7,
            HEAD,
            &Opts::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(o.kind, Kind::Merged, "{}", o.line);
        assert_eq!(
            o.merge_commit.as_deref(),
            Some("01e99ea5e46457bac035ca8a2699b6b6575b32ed")
        );
        assert!(o.line.ends_with("-> MERGED 01e99ea5 MERGED"));
        let merges: Vec<String> = gh
            .calls()
            .into_iter()
            .filter(|c| c.contains("/merge"))
            .collect();
        assert_eq!(
            merges,
            [format!(
                "api -X PUT repos/{}/pulls/7/merge-async --input -",
                s.full(REPO)
            )]
        );
        let (_, body) = gh.inputs.lock().unwrap()[0].clone();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body, crate::forge::github::merge_body(HEAD));
        assert!(body.get("bypass_rules").is_none());
    }

    /// The fake with the merge rules `first` answering before its own, and the pull
    /// request's reads `prs` after them (a bare `pulls/7` would match its other reads).
    fn fake_with(first: FakeGh, prs: &[&str]) -> FakeGh {
        let rest = fake();
        first
            .rules
            .lock()
            .unwrap()
            .extend(rest.rules.into_inner().unwrap());
        let (last, once) = prs.split_last().unwrap();
        once.iter()
            .fold(first, |g, p| g.once("pulls/7", &fixture(p)))
            .on("pulls/7", &fixture(last))
    }

    #[tokio::test(start_paused = true)]
    async fn delegated_synchronous_merge_survives_a_stalled_sent_write() {
        let s = without_receipts(settings(), &[REPO]);
        let gh = fake().on("pulls/7", &fixture("pr-open.json"));
        let opts = Opts {
            pinned_main: Some(MAIN.as_bytes().try_into().unwrap()),
            merge_until: Some(tokio::time::Instant::now() + merge::POLL_EVERY),
            ..Opts::default()
        };
        let outcome = STALL_SENT
            .scope(
                Default::default(),
                read_then_evaluate(&gh, &s, None, REPO, 7, HEAD, &opts, true, None, None),
            )
            .await
            .unwrap();
        assert_eq!(outcome.kind(), Kind::Partial, "{}", outcome.line);
        assert!(outcome.approved());
        assert_eq!(outcome.head(), HEAD);
        assert!(outcome.line.contains(&format!("sent intent for {HEAD}")));
        assert_eq!(outcome.to_json()["outcome"], "PARTIAL");
    }

    #[tokio::test(start_paused = true)]
    async fn delegated_read_back_preserves_the_poll_result() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::time::Instant;

        const PENDING: &str = r#"{"status":"pending","details":{"uuid":"u-9"}}"#;
        struct ReadBack<G> {
            gate: G,
            poll: &'static str,
            polled: AtomicBool,
            stall: bool,
            read: AtomicBool,
        }
        impl<G: Gh> Gh for ReadBack<G> {
            crate::exec::fake::scripted_landing!();

            async fn exec(
                &self,
                args: Vec<String>,
                stdin: Option<Vec<u8>>,
            ) -> Result<crate::exec::Output> {
                let reply = |body: &str| {
                    Ok(crate::exec::Output {
                        ok: true,
                        stdout: body.into(),
                        stderr: String::new(),
                    })
                };
                let call = args.join(" ");
                if call.contains("merge-async --input") {
                    return reply(PENDING);
                }
                if call.contains("merge-async/u-9") {
                    self.polled.store(true, Ordering::SeqCst);
                    return reply(self.poll);
                }
                if call.ends_with("pulls/7") && self.polled.load(Ordering::SeqCst) {
                    self.read.store(true, Ordering::SeqCst);
                    if self.stall {
                        return std::future::pending().await;
                    }
                }
                self.gate.exec(args, stdin).await
            }
        }

        let s = without_receipts(settings(), &[REPO]);
        for (poll, stall, expected) in [
            (PENDING, false, Kind::Wait),
            (PENDING, true, Kind::Wait),
            (MERGED_ASYNC, true, Kind::Partial),
            (MERGED_ASYNC, false, Kind::Partial),
        ] {
            let gh = ReadBack {
                gate: fake().on("pulls/7", &fixture("pr-open.json")),
                poll,
                polled: AtomicBool::new(false),
                stall,
                read: AtomicBool::new(false),
            };
            // One poll just before its cutoff, then one interval for read-back.
            let end =
                Instant::now() + merge::POLL_EVERY * 2 + std::time::Duration::from_millis(100);
            let opts = Opts {
                pinned_main: Some(MAIN.as_bytes().try_into().unwrap()),
                merge_until: Some(end),
                ..Opts::default()
            };
            let result = tokio::time::timeout_at(
                end + std::time::Duration::from_secs(1),
                read_then_evaluate(&gh, &s, None, REPO, 7, HEAD, &opts, true, None, None),
            )
            .await
            .expect("the helper stop must not win")
            .unwrap();
            assert!(gh.polled.load(Ordering::SeqCst));
            assert!(gh.read.load(Ordering::SeqCst));
            // A reported merge with a still-open PR retries until reconciliation expires.
            let fast = !stall && expected == Kind::Wait;
            assert_eq!(
                Instant::now(),
                if fast { end - merge::POLL_EVERY } else { end }
            );
            assert_eq!(result.kind(), expected, "{}", result.line);
            assert_eq!(result.head(), HEAD);
            if expected == Kind::Partial {
                assert!(
                    result
                        .line
                        .contains("merge reconciliation deadline reached")
                );
                assert_eq!(result.merge_commit(), None);
            } else {
                assert!(
                    result.line.contains("merge accepted") && result.line.contains("u-9"),
                    "{}",
                    result.line
                );
                assert_eq!(result.line.contains("still open"), !stall);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn evaluate_after_merge_async() {
        let s = without_receipts(settings(), &[REPO]);
        let s = &s;
        let run = |gh: FakeGh, until: Option<tokio::time::Instant>| async move {
            let o = Opts {
                merge_until: until,
                ..Opts::default()
            };
            let out = read_then_evaluate(&gh, s, None, REPO, 7, HEAD, &o, true, None, None)
                .await
                .unwrap();
            (out, gh)
        };
        let pending = "{\"status\":\"pending\",\"details\":{\"uuid\":\"u-9\"}}";
        // A transient poll failure, then merged; the pull request lags one read behind.
        let gh = fake_with(
            FakeGh::default()
                .on("merge-async --input", pending)
                .push_fail_once("merge-async/u-9", "gh: Server Error (HTTP 502)")
                .on("merge-async/u-9", MERGED_ASYNC),
            &["pr-open.json", "pr-open.json", "pr-merged.json"],
        );
        let (o, gh) = run(gh, None).await;
        assert_eq!(o.kind, Kind::Merged, "{}", o.line);
        let polls = gh.calls().iter().filter(|c| c.contains("u-9")).count();
        assert_eq!(polls, 2);
        // A landing whose gate waited past the lease's max age (30 min) before the merge:
        // the bound comes from its deadline at the merge, so the poll still runs.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(50 * 60);
        tokio::time::advance(std::time::Duration::from_secs(40 * 60)).await;
        let gh = fake_with(
            FakeGh::default()
                .on("merge-async --input", pending)
                .once("merge-async/u-9", pending)
                .on("merge-async/u-9", MERGED_ASYNC),
            &["pr-open.json", "pr-merged.json"],
        );
        let (o, gh) = run(gh, Some(deadline)).await;
        assert_eq!(o.kind, Kind::Merged, "{}", o.line);
        let polls = gh.calls().iter().filter(|c| c.contains("u-9")).count();
        assert_eq!(polls, 2);
        // Still pending at the deadline: a wait that a retry may change, not a refusal.
        let gh = fake_with(
            FakeGh::default().on("merge-async", pending),
            &["pr-open.json"],
        );
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(7);
        let (o, _) = run(gh, Some(until)).await;
        assert_eq!((o.kind, o.retry), (Kind::Wait, true), "{}", o.line);
        assert!(
            o.line.contains("merge accepted, not done yet"),
            "{}",
            o.line
        );
        assert_eq!(
            tokio::time::Instant::now(),
            until,
            "polled up to the deadline"
        );
        // Accepted, then failed: refused.
        let gh = fake_with(
            FakeGh::default().on("merge-async --input", pending).on(
                "merge-async/u-9",
                "{\"status\":\"failed\",\"details\":{\"message\":\"conflict\"}}",
            ),
            &["pr-open.json"],
        );
        let (o, _) = run(gh, None).await;
        assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
        assert!(
            o.line
                .contains("merge refused (asynchronous merge failed: conflict)")
        );
        // A success saying failed with no id (r5 on #241, finding 8): no refusal; WAIT.
        let gh = fake_with(
            FakeGh::default().on(
                "merge-async",
                "{\"status\":\"failed\",\"details\":{\"message\":\"conflict\"}}",
            ),
            &["pr-open.json"],
        );
        let (o, _) = run(gh, None).await;
        assert_eq!(o.kind, Kind::Wait, "{}", o.line);
        assert!(o.line.contains("asynchronous merge failed: conflict"));
    }

    fn behind_main_fixture() -> Fixture {
        let mut fx = gate_fixture(REPO);
        fx.s = without_receipts(fx.s, &[REPO]);
        fx.api.set(|r| {
            let root = "c".repeat(40);
            r.commit(HEAD, &root);
            r.commit(MAIN, &root);
            r.file(MAIN, "crates/x/src/lib.rs", "main");
            r.file(HEAD, "crates/x/src/lib.rs", "head");
        });
        fx
    }

    #[tokio::test]
    async fn evaluate_brings_up_to_date() {
        let fx = behind_main_fixture();
        let o = check_gate(&fx, None, REPO, HEAD, &Opts::default(), true)
            .await
            .unwrap();
        assert_eq!(o.kind, Kind::Updated, "{}", o.line);
        assert!(o.retry);
        assert_update(&fx);
    }

    #[tokio::test]
    async fn forgejo_refuses_a_push_at_the_last_read_before_update() {
        let fx = behind_main_fixture();
        // Replay the successful path up to its last pull read, immediately before POST.
        let out = check_gate(&fx, None, REPO, HEAD, &Opts::default(), true)
            .await
            .unwrap();
        assert_eq!(out.kind(), Kind::Updated, "{}", out.line);
        assert_update(&fx);
        let reads = fx
            .api
            .calls()
            .iter()
            .take_while(|c| c.method == Method::Get)
            .filter(|c| c.path.ends_with("/pulls/7"))
            .count();
        let fx = behind_main_fixture();
        fx.api.change_on_read("pulls/7", reads, |r| {
            let new = "d".repeat(40);
            r.commit(&new, HEAD);
            r.pulls.get_mut(&7).unwrap().head = new;
        });
        let out = check_gate(&fx, None, REPO, HEAD, &Opts::default(), true)
            .await
            .unwrap();
        assert_eq!(out.kind(), Kind::Blocked, "{}", out.line);
        assert!(
            out.line.contains("head moved before its update"),
            "{}",
            out.line
        );
        fx.api.assert_read_only();
    }

    // The Forgejo update POST has no expected_head_sha (#1862). Keep GitHub's pin for #1782.
    #[tokio::test]
    async fn github_update_pins_the_head_and_does_not_merge() {
        let s = without_receipts(settings(), &[REPO]);
        let gh = FakeGh::default()
            .on(
                "update-branch",
                "{\"message\":\"Updating pull request branch.\"}",
            )
            .on("pulls/7", &fixture("pr-open.json"))
            .on("issues/7/comments", &fixture("comments-clean.json"))
            .on(
                &format!("compare/{HEAD}...{MAIN}"),
                &fixture("compare.json"),
            )
            .on(
                &format!("compare/{MAIN}...{HEAD}"),
                &fixture("compare.json"),
            )
            .on(
                "git/ref/heads/main",
                &format!("{{\"object\":{{\"sha\":\"{MAIN}\"}}}}"),
            )
            .on(
                "graphql",
                &fixture("threads-page2.json")
                    .replace("\"isResolved\": false", "\"isResolved\": true"),
            );
        let o = read_then_evaluate(
            &gh,
            &s,
            None,
            REPO,
            7,
            HEAD,
            &Opts::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(o.kind, Kind::Updated, "{}", o.line);
        assert!(o.retry);
        let up = gh
            .calls()
            .into_iter()
            .find(|c| c.contains("update-branch"))
            .unwrap();
        assert!(up.contains(&format!("expected_head_sha={HEAD}")));
        assert!(!gh.calls().iter().any(|c| c.contains("/merge")));
    }

    fn assert_update(fx: &Fixture) {
        // Forgejo checks the live head immediately before requesting a merge-style update.
        let calls = fx.api.calls();
        let writes = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.method != Method::Get)
            .collect::<Vec<_>>();
        let [(i, update)] = writes.as_slice() else {
            panic!("{calls:?}")
        };
        assert_eq!(update.method, Method::Post);
        assert!(update.url.ends_with("/pulls/7/update?style=merge"));
        assert!(calls[i - 1].path.ends_with("/pulls/7"));
        assert_eq!(fx.api.state().updates, ["7"]);
    }

    #[test]
    fn unresolved_threads_block_before_tier_reads_and_clear_case_still_checks_tier_and_signoff() {
        let repo = tier::LANDING_REPO;
        let mut rules = settings().gate_rules(repo);
        rules.required_checks.clear();
        rules.verdicts.clear();
        rules.owner_bar = true;
        let opts = Opts {
            train: true,
            ..Opts::default()
        };

        let mut f = allowed();
        f.tier = None;
        f.signoff = None;
        f.owner_question = None;
        f.threads = Some(BlockingThreads {
            other: 1,
            ..BlockingThreads::default()
        });
        let step = decide(&f, repo, HEAD, &rules, &opts);
        assert!(
            matches!(step, Step::Done(ref o) if o.kind() == Kind::Blocked && o.failure == GateFailure::Unresolved),
            "unresolved review threads should block without fetching Need::Tier: {step:?}"
        );

        f.threads = Some(BlockingThreads::default());
        assert!(matches!(
            decide(&f, repo, HEAD, &rules, &opts),
            Step::Need(Need::Tier)
        ));

        f.tier = Some(LandingTier::Labeled(1));
        assert!(matches!(
            decide(&f, repo, HEAD, &rules, &opts),
            Step::Need(Need::OwnerQuestion)
        ));

        f.owner_question = Some(None);
        assert!(matches!(
            decide(&f, repo, HEAD, &rules, &opts),
            Step::Need(Need::Signoff)
        ));
    }

    /// Owner ruling 2026-12-11 (hgl-ai#1751): with `signoff_paths`, the gate reads the head's
    /// files and waits for the sign-off only when one is under a prefix, or the list is unread.
    #[test]
    fn signoff_paths_decide_whether_the_gate_waits_for_the_sign_off() {
        let repo = tier::LANDING_REPO;
        let mut rules = settings().gate_rules(repo);
        rules.required_checks.clear();
        rules.verdicts.clear();
        rules.owner_bar = true;
        rules.signoff_paths = vec!["spec/".into(), "hgl/".into()];
        let opts = Opts {
            train: true,
            ..Opts::default()
        };
        let mut f = allowed();
        f.tier = Some(LandingTier::Labeled(1));
        f.owner_question = Some(None);
        f.signoff = None;
        f.signoff_files = None;
        assert!(matches!(
            decide(&f, repo, HEAD, &rules, &opts),
            Step::Need(Need::SignoffFiles)
        ));
        let change = |path: &str, previous: Option<&str>| forge::ChangedPath {
            path: path.into(),
            previous_path: previous.map(str::to_owned),
            status: "modified".into(),
        };
        for files in [
            Err("git fetch failed".to_string()),
            Ok(vec![change("tests/a.hgl", None), change("hgl/b.hgl", None)]),
            Ok(vec![change("tests/a.md", Some("spec/a.md"))]),
        ] {
            f.signoff_files = Some(files.clone());
            assert!(
                matches!(
                    decide(&f, repo, HEAD, &rules, &opts),
                    Step::Need(Need::Signoff)
                ),
                "{files:?}"
            );
        }
        f.signoff_files = Some(Ok(vec![change("tests/a.hgl", None)]));
        let step = decide(&f, repo, HEAD, &rules, &opts);
        assert!(
            !matches!(step, Step::Need(Need::Signoff)),
            "a tests-only change is not held for a sign-off: {step:?}"
        );
        if let Step::Done(o) = &step {
            assert!(!o.line.contains("needs architect sign-off"), "{}", o.line);
        }
    }

    #[tokio::test]
    async fn gate_blocks_negated_and_undeclared_closing_keywords_and_allows_declared() {
        let fx = gate_fixture(REPO);
        fx.run(Box::pin(check_closing_keywords(&fx))).await;
    }

    async fn check_closing_keywords(fx: &Fixture) {
        let s = fx.s.clone();
        let mut rules = s.gate_rules("alpha");
        rules.required_checks.clear();
        rules.verdicts.clear();

        let eval = |pr: Pr, closes: Option<u64>| {
            let mut f = allowed();
            f.pr = pr;
            f.closing_block = None;
            f.declared_closing = None;
            let opts = Opts {
                closes,
                ..Opts::default()
            };
            let s = s.clone();
            let gh = fx.gh.clone();
            let rules = rules.clone();
            async move {
                let forge = forge::for_repo(&gh, &s, REPO).unwrap();
                let mut f = f;
                loop {
                    match decide(&f, REPO, HEAD, &rules, &opts) {
                        Step::Need(n) | Step::NeedApproved(n) => {
                            let mut rules_mut = rules.clone();
                            fill(
                                &forge,
                                &s,
                                None,
                                REPO,
                                &mut f,
                                &mut rules_mut,
                                n,
                                opts.closes,
                                Requests::Landing(None),
                                None,
                            )
                            .await
                            .unwrap();
                        }
                        other => return other,
                    }
                }
            }
        };

        let mut base_pr = Pr::from_rest(&json("pr-open.json")).unwrap();
        base_pr.head_repo = Some("hhenson/alpha".into());

        // Negated closing keyword is refused with the phrase quoted.
        let mut pr = base_pr.clone();
        pr.body = "does not close #980".into();
        match eval(pr, None).await {
            Step::Done(o) => {
                assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
                assert!(o.line.contains("\"does not close #980\""), "{}", o.line);
            }
            other => panic!("expected Blocked, got {other:?}"),
        }

        // Cross-repo closing keyword is refused.
        let mut pr = base_pr.clone();
        pr.body = "Fixes other/repo#980".into();
        match eval(pr, None).await {
            Step::Done(o) => {
                assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
                assert!(o.line.contains("\"Fixes other/repo#980\""), "{}", o.line);
            }
            other => panic!("expected Blocked, got {other:?}"),
        }

        // Declared task via branch (`codex/980-format-patterns`) passes.
        let mut pr = base_pr.clone();
        pr.body = "Closes #980".into();
        assert!(matches!(eval(pr, None).await, Step::Merge(_)));

        // Declared task via `opts.closes` passes.
        let mut pr = base_pr.clone();
        pr.body = "Closes #42".into();
        assert!(matches!(eval(pr, Some(42)).await, Step::Merge(_)));

        // Longer same-clause negation and reopen keywords are refused.
        let mut pr = base_pr.clone();
        pr.body = "We are not planning right now to fix #980 in this PR".into();
        match eval(pr, None).await {
            Step::Done(o) => {
                assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
                assert!(o.line.contains("\"fix #980\""), "{}", o.line);
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        let mut pr = base_pr.clone();
        pr.body = "Reopens #980".into();
        match eval(pr, None).await {
            Step::Done(o) => {
                assert_eq!(o.kind, Kind::Blocked, "{}", o.line);
                assert!(o.line.contains("would reopen issue"), "{}", o.line);
            }
            other => panic!("expected Blocked, got {other:?}"),
        }

        // Configured custom `branch_prefix` (`agent/`) works in gate.
        let mut s_custom = s.clone();
        s_custom.branch_prefix = "agent/".into();
        let gh = fx.gh.clone();
        let forge_custom = forge::for_repo(&gh, &s_custom, REPO).unwrap();
        let mut pr = base_pr.clone();
        pr.branch = "agent/q980-custom".into();
        pr.body = "Closes #980".into();
        let mut f = allowed();
        f.pr = pr;
        f.closing_block = None;
        f.declared_closing = None;
        fill(
            &forge_custom,
            &s_custom,
            None,
            REPO,
            &mut f,
            &mut rules.clone(),
            Need::ClosingKeywords,
            None,
            Requests::Landing(None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(f.closing_block, Some(None));

        // Forgejo gate checks commit messages entering `main` as well as PR title/body.
        struct CommitMsgTransport(String);
        impl crate::forge::http::Transport for CommitMsgTransport {
            fn send<'a>(
                &'a self,
                _req: crate::forge::http::Request<'a>,
            ) -> crate::forge::http::Boxed<'a, hgl_ai_forge::Result<crate::forge::http::Reply>>
            {
                Box::pin(async move {
                    let body = serde_json::json!([{
                        "sha": HEAD,
                        "commit": {"message": &self.0},
                        "parents": [{"sha": MAIN}],
                    }])
                    .to_string();
                    Ok(crate::forge::http::Reply {
                        status: 200,
                        headers: vec![("x-total-count".into(), Some("1".into()))],
                        body,
                    })
                })
            }
        }
        let forgejo_resolved = crate::forge::ResolvedRepo::new(
            REPO,
            crate::forge::ForgeProvider::Forgejo,
            "hhenson",
            "https://forge.example.test/forge",
            "https://forge.example.test/forge/api/v1",
            "https://forge.example.test/forge/hhenson/alpha.git",
        );
        let mut tok = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tok, b"test-token\n").unwrap();
        let forgejo_cred = || crate::forge::RoleCredential {
            token_file: Some(tok.path().to_path_buf()),
            ..Default::default()
        };
        let forgejo = crate::forge::forgejo::ForgejoForge::with_transport(
            std::sync::Arc::new(CommitMsgTransport("WIP\n\nCloses #1039.".into())),
            forgejo_resolved.clone(),
            forgejo_cred(),
        )
        .unwrap();
        let mut f_bad = allowed();
        f_bad.pr = base_pr.clone();
        f_bad.pr.head = HEAD.into();
        f_bad.main = Some(MAIN.into());
        f_bad.closing_block = None;
        f_bad.declared_closing = None;
        fill(
            &forgejo,
            &s,
            None,
            REPO,
            &mut f_bad,
            &mut rules.clone(),
            Need::ClosingKeywords,
            None,
            Requests::Landing(None),
            None,
        )
        .await
        .unwrap();
        let msg = f_bad
            .closing_block
            .flatten()
            .expect("commit Closes #1039 must block");
        assert!(msg.contains("commit "), "{msg}");
        assert!(msg.contains("undeclared issue"), "{msg}");

        // Declared task closure inside a commit message passes cleanly.
        let forgejo_ok = crate::forge::forgejo::ForgejoForge::with_transport(
            std::sync::Arc::new(CommitMsgTransport("Fix bug\n\nCloses #980.".into())),
            forgejo_resolved,
            forgejo_cred(),
        )
        .unwrap();
        let mut f_ok = allowed();
        f_ok.pr = base_pr.clone();
        f_ok.pr.head = HEAD.into();
        f_ok.main = Some(MAIN.into());
        f_ok.closing_block = None;
        f_ok.declared_closing = None;
        fill(
            &forgejo_ok,
            &s,
            None,
            REPO,
            &mut f_ok,
            &mut rules.clone(),
            Need::ClosingKeywords,
            None,
            Requests::Landing(None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(f_ok.closing_block, Some(None));

        // Body-derived `Closes-task:` is honored at gate time without crossing into `f.declared_closing`.
        let mut pr_body_only = base_pr.clone();
        pr_body_only.branch = "feature/no-task".into();
        pr_body_only.body = "Closes-task: #1039\nCloses #1039.".into();
        let mut f_body = allowed();
        f_body.pr = pr_body_only;
        f_body.closing_block = None;
        f_body.declared_closing = None;
        fill(
            &forge_custom,
            &s,
            None,
            REPO,
            &mut f_body,
            &mut rules.clone(),
            Need::ClosingKeywords,
            None,
            Requests::Landing(None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(f_body.closing_block, Some(None));
        assert!(
            f_body.declared_closing.as_deref().unwrap().is_empty(),
            "body-derived declaration must stay out of gate/lander boundary: {:?}",
            f_body.declared_closing
        );

        // Empty configured branch prefix disables branch-derived task declarations in the gate.
        let mut s_empty = s.clone();
        s_empty.branch_prefix = "".into();
        let gh_empty = fx.gh.clone();
        let forge_empty = forge::for_repo(&gh_empty, &s_empty, REPO).unwrap();
        let mut pr_q42 = base_pr;
        pr_q42.branch = "q42-docs".into();
        pr_q42.body = "Closes #42".into();
        let mut f_empty = allowed();
        f_empty.pr = pr_q42;
        f_empty.closing_block = None;
        f_empty.declared_closing = None;
        fill(
            &forge_empty,
            &s_empty,
            None,
            REPO,
            &mut f_empty,
            &mut rules.clone(),
            Need::ClosingKeywords,
            None,
            Requests::Landing(None),
            None,
        )
        .await
        .unwrap();
        assert!(
            f_empty.declared_closing.as_deref().unwrap().is_empty(),
            "empty prefix must not declare branch task: {:?}",
            f_empty.declared_closing
        );
        let msg = f_empty
            .closing_block
            .flatten()
            .expect("empty prefix must refuse undeclared Closes #42");
        assert!(msg.contains("undeclared issue"), "{msg}");
    }
}
