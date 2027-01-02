//! The bridge's commits and pushes of an implementor tree (docs/protocol.md PROTO-28,
//! hgl-ai#498): `hgl-ai work checkpoint`, the turn-end commit, `hgl-ai work status`.
//!
//! Every step runs under the tree's work lock (`<task_dir>/work.lock`), taken by the turn's
//! own processes or, at turn end, by the bridge while it still holds the turn lock, and
//! reads the head before it acts. A push is written down as owed (`work.json` `pending`)
//! before it is made and cleared once origin has the commit; a step interrupted between the
//! two finds origin holding the commit and pushes nothing again (PC-10). Pushes are
//! fast-forward only, never forced. Commits use the host's git identity (the fleet bot),
//! with the turn's seat, model and task as trailers; hooks do not run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::child::Stop;
use crate::job::Owed;
use crate::limits::{CHECKOUT_GIT, CHECKOUT_GIT_RETRY, DIAGNOSTIC_BYTES, Limits};
use crate::redact::single_line;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod aside;
pub(crate) mod follow;
mod format;

use crate::pin::Want;
use crate::{Result, TaskFile, TreeError, Trees};
use aside::Aside;

/// The work record beside `task.json`.
pub const WORK_FILE: &str = "work.json";
/// The name prefix of a step's private index files in the checkout's git directory.
const PRIVATE_PREFIX: &str = "hgl-ai-work.";
/// The ref that pins the head a step read, per local branch.
pub const HEAD_REF: &str = "refs/hgl-ai/head";
/// The ref that keeps an owed or journaled commit reachable, per local branch.
pub const OWED_REF: &str = "refs/hgl-ai/owed";
/// The lock every commit and push of the tree is made under.
pub const WORK_LOCK: &str = "work.lock";
/// The trailers a bridge commit carries. Lines of the agent's message that look like them
/// are dropped: only the bridge stamps them.
pub const TRAILERS: [&str; 3] = ["Hgl-Ai-Seat", "Hgl-Ai-Model", "Hgl-Ai-Task"];
/// How long a step waits for another holder of the work lock.
pub const LOCK_WAIT: Duration = Duration::from_secs(300);
/// The largest commit message taken, in bytes.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// How many files or lines a refusal names; the rest are counted.
pub(crate) const MAX_NAMED: usize = 10;
/// The longest label of one named file or line, in bytes.
const MAX_LABEL: usize = 200;
/// The largest file whose separators are labeled, in bytes: it is held in memory. A merge
/// with a conflict in a larger one is not kept. The files that a commit takes are far smaller.
const MAX_LABELED: u64 = if cfg!(test) { 1 << 20 } else { 64 << 20 };
/// Keep batches of explicit paths within the command line limit.
pub(crate) const PATH_BATCH: usize = 200;
/// Git settings for every write: no repository hook or file monitor runs in the bridge.
const SAFE: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
];

/// `work.json`: what the bridge knows about the tree's commits and pushes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRecord {
    /// Only another fenced follow can retry this push. It is never owed by a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) follow: Option<follow::Attempt>,
    /// Earlier push attempts can still be retried after a different offer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    follow_merges: BTreeMap<String, String>,
    /// Original writer and starting head, durable before launch through push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<(String, String)>,
    /// The last `active` whose round end was pushed. The bridge may not have heard of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrote: Option<(String, String)>,
    /// A writer whose `prepared` the bridge may have saved, until it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<Successor>,
    /// The commit that settled the last owed round end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
    /// The running or last turn's seat and model, written by the bridge at turn start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<Stamp>,
    /// The branch on origin `pushed` and `pending` are of; another one clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit origin's branch was last seen at, after a push or a check. HEAD must
    /// keep holding it: the bridge never rewrites what it pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed: Option<String>,
    /// A commit whose push is owed: written after the commit and before any remote I/O,
    /// replaced only by a commit holding it, cleared only once origin holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<String>,
    /// A commit made and about to become the branch head: written before the branch moves,
    /// so the next step finishes it, or finds it never applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committing: Option<Journal>,
    /// The merge of `main` that the role began, until its commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merging: Option<Merging>,
    /// The submodules whose pin a merge of the role moved, each with the commit at which it
    /// left the directory (hgl-ai#4661). While one stands there, no step stages it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub behind: Behind,
    /// The `main` of the last merge that the role committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// Why the last step left the tree as it was or kept its commit local; the next prompt
    /// opens with it. Bounded and escaped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// When `held` was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_at: Option<String>,
    /// One line for the next worker naming the files formatted at turn end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatted: Option<String>,
    /// Formatter errors for the head selected by the round end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format_errors: Option<(String, String)>,
    /// Archived originals to report once a round end selects a commit.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "format::read_archive_notices"
    )]
    pending_format_archives: Vec<String>,
    /// Full mappings for archives reported by identifier because the paths were too long.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    long_format_archives: Vec<String>,
    /// Original moved aside while placing a formatted file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    formatting: Option<format::Recovery>,
    /// The last Ready build that was asked for: its head, and the author's text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<(String, String)>,
    /// The headline of that Ready, by the same head. It is apart from `ready` so that the
    /// program before this field and the one after read each other's journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline: Option<(String, String)>,
    /// The order whose turn asked for that Ready, until another writer begins. Only this order
    /// again sends a Ready that waits with its pass, with no model (hgl-ai#8155).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_order: Option<String>,
    /// The last passing Ready run by its head, as the author's later turns are shown it
    /// (hgl-ai#7200). The turn that the pass starts runs no model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<(String, String)>,
    /// The run and the build of that pass, by which a later Ready at its head goes out
    /// (hgl-ai#8155). A journal from before it has `passed` alone, and that text proves none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<crate::note_send::Pass>,
    /// The build that the author last asked for before its work was done (hgl-ai#7356).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<crate::run_build::Asked>,
    /// The results of earlier commits that the author asked for with `run-build --at`, for the
    /// text of each later Ready (hgl-ai#8521).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown: Vec<crate::run_build::Shown>,
    /// The newest assign or send-back that a writer began with ([`crate::job::Job::order`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    /// A Ready whose build was not asked for, as another git held up the commit
    /// (hgl-ai#4258) or the rules were not read (hgl-ai#7933). The next writer drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsent: Option<Unsent>,
    /// The headline of a Ready that a writer dropped from `unsent`, until a prompt that says
    /// so is delivered (hgl-ai#7933).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untold: Option<String>,
    /// The task's pull request, as the last note that names one has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// The issue of each question to the owner that was not of this task when it was asked
    /// (hgl-ai#4504). The handoff lists open questions by their ids alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub elsewhere: BTreeMap<String, String>,
    /// The comments on the task that each session was given, by the session's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub given: BTreeMap<String, Given>,
    /// Originals kept in `tmp/orig.<hash>*` on platforms without kernel lease exclusivity,
    /// keyed by filename in `tmp/`. Their entries go when the merge ends; a scratch file
    /// without writer exclusion stays until task tree removal (hgl-ai#5681).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub archived: BTreeMap<String, Archived>,
}

/// The SHA-256 of what each comment said, by the comment's ID.
pub type Given = BTreeMap<String, String>;

/// The commit at which each submodule's directory was left, by its path.
pub type Behind = BTreeMap<String, String>;

/// The Ready of a turn that could not commit or had no rules. Only the same `order` again sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsent {
    pub order: String,
    pub build: crate::target::Choice,
    pub said: crate::note_send::Said,
}

impl WorkRecord {
    pub(crate) fn format_errors(&self, head: &str) -> Option<&str> {
        self.format_errors
            .as_ref()
            .filter(|(at, _)| at == head)
            .map(|(_, text)| text.as_str())
    }

    /// The record of the passing Ready run at `head`.
    pub(crate) fn passed(&self, head: &str) -> Option<&str> {
        let kept = self.passed.as_ref().filter(|(at, _)| at == head);
        kept.map(|(_, text)| text.as_str())
    }

    /// No Ready waits with a pass any more: one went out, or another takes its place. The
    /// pass stays for a Ready that an author asks for.
    pub(crate) fn settle_pass(&mut self) {
        if let Some(pass) = &mut self.pass {
            pass.unsent = None;
        }
    }

    /// The release pass at `head`, for a Ready of a later turn. Its pull request is the one
    /// that the task has by now.
    pub(crate) fn pass(&self, head: &str) -> Option<crate::note_send::Pass> {
        let mut pass = self.pass.clone().filter(|pass| pass.head == head)?;
        pass.pr = self.pr.or(pass.pr);
        Some(pass)
    }

    pub fn activate(&mut self, next: Successor) {
        self.stamp = Some(next.stamp);
        self.active = Some((next.turn, next.start));
        // Its order comes before the one of a Ready that waits.
        self.ready_order = None;
    }

    /// Settle what became of a `prepared` whose answer never came. The bridge saved it where
    /// the debt that it names now is that writer's own. A bridge that names no writer has
    /// saved it where the debt is another one than the writer followed.
    pub(crate) fn settle_successor(&mut self, owed: Option<&Owed>) {
        if let Some(next) = self.successor.take()
            && let Some(owed) = owed
            && match &owed.writer {
                Some(writer) => *writer == next.turn,
                None => self.checkpoint.as_ref().is_none_or(|c| c.end != owed.turn),
            }
        {
            self.activate(next);
        }
    }

    /// The turn that owes `owed`, and the head that it started from. `start` is the tree's
    /// own, for a journal that has lost its writer. The error names two writers for one debt.
    ///
    /// Without a word of the bridge or the journal the first is the end's id. It holds the
    /// start in the journal and names nobody: see [`is_writer`].
    pub(crate) fn debtor(
        &self,
        owed: &Owed,
        start: &str,
    ) -> std::result::Result<(String, String), String> {
        let named = owed.writer.as_deref();
        let is = |writer: &str| named.is_none_or(|n| n == writer) || writer == owed.turn;
        let kept = self.checkpoint.as_ref().filter(|c| c.end == owed.turn);
        let kept = kept.map(|c| (&c.writer, &c.start));
        let held = kept.or(self.active.as_ref().map(|(writer, start)| (writer, start)));
        if let (Some(named), Some((writer, _))) = (named, held)
            && !is(writer)
        {
            return Err(format!(
                "the journal names turn {writer} as the writer of the owed round end, and the bridge names {named}"
            ));
        }
        // What was paid last can be of a turn before this one.
        let wrote = self.wrote.as_ref().filter(|(writer, _)| is(writer));
        let (writer, start) = match held.or(wrote.map(|(writer, start)| (writer, start))) {
            Some((writer, start)) => (writer.as_str(), start.as_str()),
            None => (owed.turn.as_str(), self.pushed.as_deref().unwrap_or(start)),
        };
        Ok((named.unwrap_or(writer).to_owned(), start.to_owned()))
    }

    /// Keep who owes `owed` until it is paid. The end's id, which an earlier program put
    /// there, gives way to the writer.
    pub(crate) fn recover(&mut self, owed: &Owed, debtor: &(String, String), stamp: Stamp) {
        self.stamp.get_or_insert(stamp);
        if self
            .active
            .as_ref()
            .is_none_or(|(writer, _)| *writer == owed.turn)
        {
            self.active = Some(debtor.clone());
        }
    }
}

/// Whether the journal's `writer` is a turn, and not the id of the end that `owed` names.
pub(crate) fn is_writer(writer: &str, owed: &Owed) -> bool {
    crate::job::turn_id(writer) && writer != owed.turn
}

/// The writer that a `prepared` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Successor {
    pub turn: String,
    pub start: String,
    pub stamp: Stamp,
}

/// An owed round end with a commit of its own. No later step adds to it: what the tree
/// holds past `committed` is the next writer's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The bridge's id of the owing end.
    pub end: String,
    /// The turn that owed it.
    pub writer: String,
    pub start: String,
    pub committed: String,
}

/// One original conflicted file held in `<dir>/tmp/orig.<hash>*` while its merge lives on
/// platforms without kernel lease exclusivity (hgl-ai#5681).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archived {
    /// Journal path key ([`path_key`]).
    pub path: String,
    /// Expected print when archived.
    pub print: String,
}

/// A merge that the role began and the model settles by editing files alone (hgl-ai#2991).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merging {
    pub base: String,
    /// The work tree as the merge left it; none while the merge runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// Set when a started run is given its prompt ([`Trees::mark_merge`]). Until then no
    /// model wrote: the merge can be undone.
    #[serde(default)]
    pub shown: bool,
    /// The last run that was shown the merge ended well. Until then a work tree as the merge
    /// left it is nobody's resolution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accepted: bool,
    /// A model asked for the merge afresh: all of it goes, with every other change. A role
    /// that dies in that has the next one go on with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undoing: bool,
    /// The undo has begun to move files of the merge aside: what each of them held, by its
    /// path in [`path_key`]'s form. The next step goes on with the undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restoring: Option<Prints>,
    /// The branch's head when the merge began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The merge's tree after its separators were labeled, built from the merge itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labeled: Option<String>,
    /// Conflicted paths found modified on disk while labeling separators (in [`path_key`]'s
    /// form), so selective undo and later `drop_merge` preserve them even if Git normalizes
    /// their bytes or ignores their mode bits (hgl-ai#5681).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dirty: BTreeSet<String>,
    /// Where it conflicts: the local files and directories that were ignored before it.
    /// What settles a `.gitignore` can bare them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    /// The sizes of the conflict markers that it wrote; none where they are not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizes: Option<std::collections::BTreeSet<usize>>,
}

/// What files hold, with their kinds, by path.
pub type Prints = BTreeMap<String, String>;

/// A commit and the head it was made on, journaled before the branch moves to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub commit: String,
    pub parent: String,
    /// The merge heads the commit took from `MERGE_HEAD`; empty for one parent. Only a
    /// `MERGE_HEAD` naming exactly these is the commit's to finish.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<String>,
    /// SHA-256 of the tree's index when the commit was made: only that index is the
    /// commit's to replace; one changed since is left as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    /// The commit settles the index's unmerged entries, from the files of the role's merge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settles: bool,
    /// A pin updater's commit, made from its parent and never from the checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pins: bool,
}

/// A path as its worker is told of it: escaped and never cut, for the worker has no Git to
/// tell two long names apart.
fn whole(path: &[u8]) -> String {
    single_line(&String::from_utf8_lossy(path), usize::MAX)
}

/// One unmerged path of a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: String,
    pub kind: &'static str,
    /// The file has conflict markers.
    pub marked: bool,
    /// A submodule's commit, which no edit can settle.
    pub pin: bool,
}

/// What became of a merge of main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Merged {
    /// The branch has the commit, or the role's merge waits for its commit.
    Yes,
    /// Nothing was merged, and why.
    No(String),
    /// Nothing was merged: the branch is not at the head that the merge is for, and why.
    Stale(String),
}

/// What a merge of main is for. It decides which one stays in the checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeFor {
    /// The caller reads the index and undoes the merge under the same lock.
    Follow,
    /// A conflict that was sent back: the worker settles what it leaves.
    SentBack,
    /// The start of any other turn. The same, but not where it bares ignored local files.
    Start,
    /// A Ready build. No model comes after it, so only a clean merge stays.
    Ready,
}

/// Who a commit is for: the turn's seat and model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub seat: String,
    pub family: String,
    pub model: String,
}

impl Stamp {
    /// The pin updater, which runs no model: its commits hold pins alone (hgl-ai#3100).
    fn pins(&self) -> bool {
        self.model.is_empty()
    }
}

/// A hygiene rule. Only its name is ever told, never the text it found.
#[derive(Debug, Clone)]
pub struct Rule {
    pub name: &'static str,
    pub finds: regex::Regex,
}

/// The hygiene rules in one line for the prompt (hgl-ai#4242).
pub const HYGIENE: &str = "The commit is refused if a line you add holds a full path in a home directory or in a session's directory under `/tmp`, or if you leave a cache, build, log, virtual environment or merge leftover file. Where code or a test needs such a path, build it when it runs, as in `[\"/\", \"home\"].concat()`.";

/// What a commit must not take (`[github] hygiene_*`, `[bridge] max_file_bytes`).
#[derive(Debug, Clone)]
pub struct Rules {
    pub files: Vec<Rule>,
    pub lines: Vec<Rule>,
    pub max_file_bytes: u64,
    /// Linux: the PID namespace in which every process that can touch the checkout is
    /// visible, the bridge's (agents' processes run in it or below it). A step running in
    /// any other, or with none given, cannot see every git writer: it defers.
    pub pid_ns: Option<String>,
}

impl Rules {
    pub fn new() -> Result<Rules> {
        // v2 defaults. The turn contract supplies no per-repository overrides.
        let compile = |pats: &[(&'static str, &str)]| -> Result<Vec<Rule>> {
            pats.iter()
                .map(|(name, p)| {
                    let finds = regex::Regex::new(p)
                        .map_err(|e| TreeError::Invalid(format!("hygiene pattern {p:?}: {e}")))?;
                    Ok(Rule { name, finds })
                })
                .collect()
        };
        Ok(Rules {
            files: compile(&[
                ("cache-file", r"(^|/)__pycache__/"),
                ("cache-file", r"\.pyc$"),
                ("build-output", r"(^|/)target/"),
                ("leftover-file", r"\.keep/"),
                ("leftover-file", r"\.orig$"),
                ("leftover-file", r"\.rej$"),
                ("virtual-env", r"(^|/)\.venv"),
                ("log-file", r"\.log$"),
            ])?,
            lines: compile(&[
                ("home-path", r"/(?:home|Users)/[A-Za-z]"),
                ("session-path", r"/(?:tmp)/claude[-]"),
            ])?,
            max_file_bytes: 5_000_000,
            pid_ns: own_pid_ns(),
        })
    }
}

/// Why a step made no commit or kept it local. Named files and lines are bounded, escaped
/// and redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The message is empty, or too long.
    Message(String),
    /// HEAD is off the tree's branch, an operation is in progress, or the branch no longer
    /// holds what origin has (rewritten history).
    Blocked(String),
    /// Another git holds the checkout for now: the same step can pass once it ends.
    Busy(String),
    /// Unmerged paths, or conflict markers in a merge's resolution.
    Conflict(Named),
    /// Local files that were ignored before the role's merge, and are not now.
    Bared(Named),
    /// Files or added lines `[github] hygiene_*` match.
    Hygiene(Hits),
    /// Files over `[bridge] max_file_bytes`.
    Size(Named),
    /// Origin refused the push; the commit stays local.
    Push {
        local: String,
        remote: Option<String>,
        why: String,
    },
}

/// What one hygiene rule refused: a file by its name, or a line added to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub rule: &'static str,
    pub path: String,
    pub line: Option<u64>,
}

impl fmt::Display for Hit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}", self.rule, self.path)?;
        self.line.map_or(Ok(()), |line| write!(f, ":{line}"))
    }
}

/// A bounded list of hits and the count left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hits {
    pub items: Vec<Hit>,
    pub omitted: usize,
}

impl Hits {
    fn push(&mut self, rule: &Rule, path: &str, line: Option<u64>) {
        if self.items.len() < MAX_NAMED {
            self.items.push(Hit {
                rule: rule.name,
                path: single_line(path, MAX_LABEL),
                line,
            });
        } else {
            self.omitted += 1;
        }
    }

    /// The role's word that the commit of `turn` was refused (evt.roles.blocked.v1).
    pub(crate) fn event(&self, turn: &str) -> Value {
        let at = self.items.iter().map(|hit| {
            let mut at = json!({"rule":hit.rule,"path":hit.path});
            if let Some(line) = hit.line {
                at["line"] = json!(line);
            }
            at
        });
        let mut refused = json!({"turn":turn,"at":at.collect::<Vec<_>>()});
        if self.omitted > 0 {
            refused["omitted"] = json!(self.omitted);
        }
        let text = format!(
            "The commit was refused: {self}. The files are still in the checkout. Put each one right, or delete it if it is a leftover. {HYGIENE}\n"
        );
        json!({"kind":"evt.roles.blocked","body":{"text":text,"commit_refused":refused}})
    }
}

impl fmt::Display for Hits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let items: Vec<String> = self.items.iter().map(Hit::to_string).collect();
        f.write_str(&items.join(", "))?;
        if self.omitted > 0 {
            write!(f, ", and {} more", self.omitted)?;
        }
        Ok(())
    }
}

/// A bounded list of labels and the count left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Named {
    pub items: Vec<String>,
    pub omitted: usize,
}

impl Named {
    fn push(&mut self, label: &str) {
        if self.items.len() < MAX_NAMED {
            self.items.push(single_line(label, MAX_LABEL));
        } else {
            self.omitted += 1;
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.omitted == 0
    }
}

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.items.join(", "))?;
        if self.omitted > 0 {
            write!(f, ", and {} more", self.omitted)?;
        }
        Ok(())
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Message(why) => write!(f, "no commit: {why}"),
            Refused::Blocked(why) | Refused::Busy(why) => write!(f, "no commit: {why}"),
            Refused::Conflict(n) => write!(f, "no commit: unresolved conflict: {n}"),
            Refused::Bared(n) => write!(
                f,
                "no commit: the merge no longer ignores local files: {n}. Ignore them again in .gitignore, or remove them"
            ),
            Refused::Hygiene(hits) => write!(f, "no commit: hygiene: {hits}"),
            Refused::Size(n) => write!(f, "no commit: over [bridge] max_file_bytes: {n}"),
            Refused::Push { local, remote, why } => write!(
                f,
                "push refused, the commit stays local: local {local}, origin {}: {why}",
                remote.as_deref().unwrap_or("(no branch)")
            ),
        }
    }
}

/// Try a step again while another git holds the checkout (hgl-ai#4242), for as long as
/// `[roles] checkout_git` and until a controller's end.
pub(crate) async fn while_busy<T>(
    stop: &Stop,
    mut step: impl AsyncFnMut() -> Result<std::result::Result<T, Refused>>,
) -> Result<std::result::Result<T, Refused>> {
    let since = tokio::time::Instant::now();
    loop {
        let mut out = step().await;
        let (Ok(Err(Refused::Busy(why))) | Err(TreeError::Busy(why))) = &mut out else {
            return out;
        };
        let limits = Limits::read(&stop.env);
        let left = limits.get(&CHECKOUT_GIT).saturating_sub(since.elapsed());
        if left.is_zero() {
            *why = format!(
                "{why}, and the wait for it is over: {}",
                limits.shown(&CHECKOUT_GIT)
            );
            return out;
        }
        tracing::warn!("{why}; trying again");
        tokio::select! {
            () = stop.asked() => return out,
            () = tokio::time::sleep(left.min(limits.get(&CHECKOUT_GIT_RETRY))) => {}
        }
    }
}

/// What a step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    /// The commit it made, if any.
    pub commit: Option<String>,
    /// HEAD after the step: origin's branch has it.
    pub head: String,
    /// Whether it pushed (`false`: origin already had `head`).
    pub pushed: bool,
}

/// `hgl-ai work status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The branch on origin.
    pub branch: String,
    /// The local branch the tree should be on.
    pub local: String,
    /// The branch checked out; `None` when HEAD is detached.
    pub on: Option<String>,
    pub head: String,
    /// Origin's branch: `Ok(None)` when it is not there yet, `Err` when it cannot be read.
    pub pushed: std::result::Result<Option<String>, String>,
    /// An operation in progress (`merge`, `rebase`, ...).
    pub operation: Option<&'static str>,
    /// `git status --porcelain` lines, bounded and escaped.
    pub changed: Named,
    pub record: WorkRecord,
}

/// What a turn-end or checkpoint step stops at (tests stop it between the commit and the
/// push, as a bridge killed there would).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Until {
    Push,
    /// Preserve the old writer's admissible changes before another writer
    /// repairs the rest. No push or merge completion.
    BeforeRepair,
    /// After the commit is the branch head and owed: main can still be merged onto it.
    Commit,
    /// After the journal is written, before the branch moves.
    #[cfg(test)]
    Journal,
    /// After the branch moved, before the index and the debt are written.
    #[cfg(test)]
    Ref,
    /// After the branch moved, holding both locks, before the index is replaced.
    #[cfg(test)]
    Locked,
    /// After the index was replaced, before the debt is written.
    #[cfg(test)]
    Installed,
}

pub fn read_work(dir: &Path) -> Result<WorkRecord> {
    let p = dir.join(WORK_FILE);
    match crate::read_regular(&p) {
        Ok(s) => serde_json::from_str(&s).map_err(|source| TreeError::Json { path: p, source }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(WorkRecord::default()),
        Err(e) => Err(TreeError::io(&p, e)),
    }
}

/// Write the record through a fresh temporary file and a rename.
pub fn write_work(dir: &Path, rec: &WorkRecord) -> Result<()> {
    let tmp = write_beside(dir, rec, &std::process::id().to_string())?;
    let p = dir.join(WORK_FILE);
    std::fs::rename(&tmp, &p).map_err(|e| TreeError::io(&p, e))
}

/// Write the record to the temporary file `name`, which a rename makes the record.
fn write_beside(dir: &Path, rec: &WorkRecord, name: &str) -> Result<PathBuf> {
    let p = dir.join(WORK_FILE);
    // In the tree's scratch when it has one: a file left by a step stopped here is no
    // entry that keeps the tree from a clean removal (PROTO-25).
    let scratch = Some(dir.join("tmp"))
        .filter(|t| std::fs::symlink_metadata(t).is_ok_and(|m| m.is_dir()))
        .unwrap_or(dir.to_path_buf());
    let tmp = scratch.join(format!(".{WORK_FILE}.{name}.tmp"));
    let text = serde_json::to_string_pretty(rec).map_err(|source| TreeError::Json {
        path: p.clone(),
        source,
    })?;
    let _ = std::fs::remove_file(&tmp);
    write_new(&tmp, text.as_bytes())?;
    Ok(tmp)
}

/// The record without its [`Unsent`], written and not yet in force (hgl-ai#6699). Until
/// [`Self::commit`] the Ready is kept, also where the role is killed. The commit needs no new
/// file, so it can pass where a write fails.
pub struct WithoutUnsent {
    dir: PathBuf,
    was: WorkRecord,
    tmp: PathBuf,
}

impl WithoutUnsent {
    /// Only for the turn that has the claim of the task: the file has one name, so what a
    /// killed role left is replaced.
    pub fn stage(dir: &Path) -> Result<Self> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let was = read_work(dir)?;
        let mut next = was.clone();
        next.unsent = None;
        let tmp = write_beside(dir, &next, "unsent")?;
        let dir = dir.to_path_buf();
        Ok(Self { dir, was, tmp })
    }

    pub fn commit(self) -> Result<()> {
        let _lock = WorkLock::take(&self.dir, LOCK_WAIT)?;
        let mut now = read_work(&self.dir)?;
        if now != self.was {
            now.unsent = None;
            return write_work(&self.dir, &now);
        }
        let p = self.dir.join(WORK_FILE);
        std::fs::rename(&self.tmp, &p).map_err(|e| TreeError::io(&p, e))
    }
}

impl Drop for WithoutUnsent {
    fn drop(&mut self) {
        // Not there after a commit.
        let _ = std::fs::remove_file(&self.tmp);
    }
}

fn write_new(p: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = o.open(p).map_err(|e| TreeError::io(p, e))?;
    f.write_all(bytes).map_err(|e| TreeError::io(p, e))?;
    f.sync_all().map_err(|e| TreeError::io(p, e))
}

/// The work lock, held until dropped.
pub struct WorkLock(std::fs::File);

impl WorkLock {
    /// Take `<dir>/work.lock`, waiting up to `wait` for another holder. Never follows a
    /// symlink at its path.
    pub fn take(dir: &Path, wait: Duration) -> Result<WorkLock> {
        let p = dir.join(WORK_LOCK);
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.custom_flags(libc::O_NOFOLLOW);
        }
        let file = o.open(&p).map_err(|e| TreeError::io(&p, e))?;
        let until = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(WorkLock(file)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(TreeError::Invalid(format!(
                        "the work lock is held by another step after {}s",
                        wait.as_secs()
                    )));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(TreeError::io(&p, e)),
            }
        }
    }
}

impl Drop for WorkLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The commit message: the agent's text without trailer look-alikes, then the stamp.
fn message(text: &str, stamp: &Stamp, file: &TaskFile) -> std::result::Result<String, Refused> {
    if text.len() > MAX_MESSAGE {
        return Err(Refused::Message(format!(
            "the message is over {MAX_MESSAGE} bytes"
        )));
    }
    let own = |l: &str| {
        let l = l.trim_start().to_ascii_lowercase();
        TRAILERS
            .iter()
            .any(|t| l.starts_with(&format!("{}:", t.to_ascii_lowercase())))
    };
    let body: Vec<&str> = text.lines().filter(|l| !own(l)).collect();
    let body = body.join("\n");
    let body = body.trim();
    if body.is_empty() {
        return Err(Refused::Message("the message is empty".into()));
    }
    // A pin updater runs no model, and its commit names none.
    let model = if stamp.pins() {
        String::new()
    } else {
        format!("{}: {}/{}\n", TRAILERS[1], stamp.family, stamp.model)
    };
    Ok(format!(
        "{body}\n\n{}: {}\n{model}{}: {}#{}\n",
        TRAILERS[0], stamp.seat, TRAILERS[2], file.repo, file.issue
    ))
}

/// The turn-end subject when the agent gave none.
pub fn wip_message(file: &TaskFile, seat: &str) -> String {
    format!("wip: {}#{} turn end ({seat})", file.repo, file.issue)
}

/// Added lines of a `-U0` diff: (the file's section, counted from 0 in the order git lists
/// them, line in the new file, text). Sections pair with `--name-only -z` names of the same
/// diff, so a path is never read from a patch header (quoted, or with a trailing tab).
fn added_lines(diff: &str) -> (Vec<(usize, u64, &str)>, usize) {
    let mut out = Vec::new();
    let mut section: Option<usize> = None;
    let (mut old_left, mut new_left, mut line) = (0u64, 0u64, 0u64);
    for l in diff.lines() {
        if old_left > 0 || new_left > 0 {
            if let Some(t) = l.strip_prefix('+') {
                if let Some(i) = section {
                    out.push((i, line, t));
                }
                line += 1;
                new_left = new_left.saturating_sub(1);
            } else if l.starts_with('-') {
                old_left = old_left.saturating_sub(1);
            } else if l.starts_with(' ') {
                line += 1;
                old_left = old_left.saturating_sub(1);
                new_left = new_left.saturating_sub(1);
            }
            continue;
        }
        if l.starts_with("diff --git ") {
            section = Some(section.map_or(0, |i| i + 1));
        } else if l.starts_with("@@ ")
            && let Ok(hunk) = crate::git_patch::hunk(l.as_bytes())
        {
            (old_left, new_left, line) = (hunk.old_len, hunk.new_len, hunk.new);
        }
    }
    (out, section.map_or(0, |i| i + 1))
}

impl Trees {
    /// What git said of a failure, as one line for a message.
    pub(crate) fn diagnostic(&self, text: &str) -> String {
        let most = Limits::read(&self.git.stop.env).count(&DIAGNOSTIC_BYTES);
        single_line(text.trim(), most as usize)
    }

    /// Record the turn's stamp before the agent starts (assist and bridge modes), and return
    /// the record: its `held` opens the prompt.
    pub fn work_begin(&self, dir: &Path, stamp: Stamp) -> Result<WorkRecord> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        if rec.stamp.as_ref() != Some(&stamp) {
            rec.stamp = Some(stamp);
            write_work(dir, &rec)?;
        }
        Ok(rec)
    }

    /// `hgl-ai work checkpoint`: commit every change with `text` as the message and push.
    pub async fn work_checkpoint(
        &self,
        dir: &Path,
        file: &TaskFile,
        text: &str,
        rules: &Rules,
    ) -> Result<std::result::Result<Done, Refused>> {
        self.work_step(dir, file, Some(text), rules, Until::Push)
            .await
    }

    /// The turn end: commit what the turn left (`wip:` subject), adopt the agent's own
    /// commits, push. A refusal leaves the tree as it is and is recorded for the next prompt.
    pub async fn work_turn_end(
        &self,
        dir: &Path,
        file: &TaskFile,
        rules: &Rules,
    ) -> Result<std::result::Result<Done, Refused>> {
        self.work_step(dir, file, None, rules, Until::Push).await
    }

    pub(crate) async fn work_step(
        &self,
        dir: &Path,
        file: &TaskFile,
        text: Option<&str>,
        rules: &Rules,
        until: Until,
    ) -> Result<std::result::Result<Done, Refused>> {
        self.tracked_step(dir, file, (text, &[]), rules, until, &mut None)
            .await
    }

    // Record the exact boundary between selecting a committed head and
    // attempting remote I/O, including errors looking up the remote.
    pub(crate) async fn tracked_step(
        &self,
        dir: &Path,
        file: &TaskFile,
        what: (Option<&str>, &[Want]),
        rules: &Rules,
        until: Until,
        committed: &mut Option<String>,
    ) -> Result<std::result::Result<Done, Refused>> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        let out = self
            .step_locked(dir, file, what, rules, until, &mut rec, committed)
            .await;
        // A test stop is a kill: nothing after it runs.
        #[cfg(test)]
        if matches!(&out, Err(TreeError::Invalid(m)) if m.starts_with("stopped ")) {
            return out;
        }
        // The owed or journaled commit stays reachable until paid; the ref goes after.
        if let Some(local) = file.local().filter(|_| !file.review) {
            let owed = rec
                .committing
                .as_ref()
                .map(|j| j.commit.as_str())
                .or(rec.pending.as_deref());
            if let Err(e) = self.keep(&self.checkout, local, owed) {
                tracing::warn!("keeping the owed commit reachable: {e}");
            }
        }
        match &out {
            Ok(Ok(_)) => {
                rec.held = None;
                rec.held_at = None;
            }
            Ok(Err(why)) => {
                rec.held = Some(single_line(&why.to_string(), 2048));
                rec.held_at = Some(crate::utc_now_stamp());
            }
            Err(e) => {
                rec.held = Some(single_line(&format!("commit or push failed: {e}"), 2048));
                rec.held_at = Some(crate::utc_now_stamp());
            }
        }
        write_work(dir, &rec)?;
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn step_locked(
        &self,
        dir: &Path,
        file: &TaskFile,
        (text, pins): (Option<&str>, &[Want]),
        rules: &Rules,
        until: Until,
        rec: &mut WorkRecord,
        committed: &mut Option<String>,
    ) -> Result<std::result::Result<Done, Refused>> {
        let (Some(branch), false) = (file.branch.as_deref(), file.review) else {
            return Err(TreeError::Invalid("not an implementor tree".into()));
        };
        let Some(stamp) = rec.stamp.clone() else {
            return Ok(Err(Refused::Blocked(
                "no turn stamp in work.json: the bridge does not commit in this tree ([bridge] work = \"agent\")".into(),
            )));
        };
        let local = file.local().unwrap_or(branch);
        let src = self.checkout.clone();
        let Some(git_dir) = self.git.checkout_git_dir(&src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        // The tree's `index.lock` is never removed here: a git waiting for its editor may own
        // it with its descriptor closed. The bridge clears a stale one between turns.
        clear_private_indexes(&git_dir);
        // A dead step's locks (marked) go first, whatever this step does next.
        reclaim_marked(&git_dir);
        rec.behind = self.still_behind(&src, &rec.behind)?;
        let repair = until == Until::BeforeRepair;
        if repair
            && self.off_branch(&src, local)?.is_some()
            && (self
                .git
                .output(&src, ["symbolic-ref", "--quiet", "HEAD"])?
                .ok
                || self.rev(&src, "HEAD")? == self.rev(&src, format!("refs/heads/{local}"))?)
        {
            // A named side branch keeps its commits. Leave a divergent
            // detached commit for manual repair. Never force a checkout.
            self.git
                .run(&src, args(&["switch", "--no-guess", "--", local]))?;
        }
        if let Some(why) = self.off_branch(&src, local)? {
            return Ok(Err(Refused::Blocked(why)));
        }
        if rec.branch.as_deref() != Some(branch) {
            // A tree moved to another branch (an adopted pull request): a new history.
            rec.branch = Some(branch.to_string());
            rec.pushed = None;
            rec.pending = None;
            rec.committing = None;
        }
        // The checkout is the step's from here: git's own `index.lock` is held through the
        // checks, the staging, the branch move and the index installation, so no checkout,
        // merge, abort or staging of anyone else's can start. One already past its index
        // write (a checkout about to move HEAD, an abort about to drop `MERGE_HEAD`) finishes
        // while the step stages: `HEAD.lock` is taken only after the staging, and HEAD and
        // the merge state are verified then, before anything is written.
        let Some(mut locks) = CheckoutLocks::take(&git_dir)? else {
            let why = "the index is locked by a running git";
            return if rec.committing.is_some() {
                Err(TreeError::Busy(format!("{why}; the journal is kept")))
            } else {
                Ok(Err(Refused::Busy(why.into())))
            };
        };
        let mut format_errors = String::new();
        let _ = format::recover(&src, dir, &git_dir, rec)?;
        // A commit a stopped step journaled: finished, or found never applied.
        if let Some(j) = rec.committing.clone() {
            self.finish_journal(dir, &src, &git_dir, local, &j, rec, &mut locks, rules)?;
        }
        // The merge state, read once under the locks: the commit is made of it and the
        // branch moves only while it is exactly this.
        let merge = merge_heads(&git_dir)?;
        let merging = merge.is_some();
        if let Some(op) = operation(&git_dir).filter(|op| *op != "merge") {
            return Ok(Err(Refused::Blocked(format!("a {op} is in progress"))));
        }
        let mut unmerged = Named::default();
        let conflicted = self.unmerged(&src)?;
        for p in &conflicted {
            unmerged.push(&String::from_utf8_lossy(p));
        }
        // The model has no Git to stage with. In the role's own merge its files settle the
        // conflict, and only a marker left in one refuses the commit.
        let settles = !unmerged.is_empty()
            && !repair
            && rec.merging.as_ref().map(|m| std::slice::from_ref(&m.base)) == merge.as_deref();
        if !unmerged.is_empty() && !repair && !settles {
            return Ok(Err(Refused::Conflict(unmerged)));
        }
        // The task branch's own tip, pinned as it is read (one ref update): a rewind and a
        // gc meanwhile cannot prune it, and HEAD (verified above, held since) lends nothing.
        let pin = format!("{HEAD_REF}/{local}");
        self.git.run(
            &src,
            args(&[
                "update-ref",
                "--no-deref",
                &pin,
                &format!("refs/heads/{local}"),
            ]),
        )?;
        let before = self.rev(&src, &pin)?;
        if let Some(why) = self.lacks_recorded(&src, &before, rec)? {
            return Ok(Err(Refused::Blocked(why)));
        }
        let msg = match message(
            text.map(str::to_string)
                .or_else(|| crate::pin::message(pins))
                .unwrap_or_else(|| wip_message(file, &stamp.seat))
                .as_str(),
            &stamp,
            file,
        ) {
            Ok(m) => m,
            Err(r) => return Ok(Err(r)),
        };
        let staged = private_index(&git_dir, "staged");
        let excluded = repair.then(|| conflicted.into_iter().collect());
        let own = rec
            .merging
            .as_ref()
            .filter(|m| merge.as_deref() == Some(std::slice::from_ref(&m.base)));
        let ignored = own.map_or_else(Vec::new, |m| m.ignored.clone());
        let sizes = own.and_then(|m| m.sizes.clone());
        let behind = rec.behind.clone();
        let prepared = self
            .prepare_commit(
                &src,
                dir,
                &git_dir,
                &staged,
                &before,
                merge.as_deref().unwrap_or_default(),
                &msg,
                rules,
                excluded,
                stamp.pins().then_some(pins),
                &behind,
                &ignored,
                sizes.as_ref(),
                (text.is_none() && !repair && !stamp.pins()).then_some(&mut *rec),
                &mut format_errors,
            )
            .await;
        let journal = match prepared {
            Ok(Ok(Some(j))) => Some(Journal { settles, ..j }),
            Ok(Ok(None)) => None,
            Ok(Err(r)) => {
                let _ = std::fs::remove_file(&staged);
                return Ok(Err(r));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&staged);
                return Err(e);
            }
        };
        // After the staging, under `HEAD.lock`: HEAD still the task branch and the merge
        // state still the one staged with, or nothing is written.
        // A git still running in the checkout (a checkout or an abort past its index write,
        // not yet done) may have changed what was staged and may yet move HEAD or drop the
        // merge: nothing is published while one runs. The step lets the locks go, so the
        // writer can finish, and is deferred to the next one.
        let verified = if !locks.hold_head()? {
            Some(Refused::Busy("HEAD is locked by a running git".into()))
        } else if !locks.on_branch(local)? {
            Some(Refused::Blocked(
                "HEAD left the task branch during the step".into(),
            ))
        } else if merge_heads(&git_dir)? != merge {
            Some(Refused::Blocked(
                "the merge state changed during the step".into(),
            ))
        } else {
            git_running(&src, rules)?
        };
        if let Some(why) = verified {
            let _ = std::fs::remove_file(&staged);
            return Ok(Err(why));
        }
        if let Err(e) = check_archived(dir, rec) {
            let _ = std::fs::remove_file(&staged);
            return Ok(Err(Refused::Blocked(e.to_string())));
        }
        let commit = journal.as_ref().map(|j| j.commit.clone());
        let head = match &journal {
            None => {
                let _ = std::fs::remove_file(&staged);
                drop(locks);
                before
            }
            Some(j) if repair && (merging || !unmerged.is_empty()) => {
                // The only change is this compare-and-set. A restart sees
                // either the old tip or the snapshot, with the original
                // index, merge state and work tree intact in both cases.
                let _ = std::fs::remove_file(&staged);
                if let Err(why) =
                    self.move_branch(&src, &git_dir, local, j, &mut locks, None, until)?
                {
                    return Ok(Err(Refused::Blocked(why)));
                }
                drop(locks);
                j.commit.clone()
            }
            Some(j) => {
                if j.merged != merge.clone().unwrap_or_default() {
                    let _ = std::fs::remove_file(&staged);
                    return Ok(Err(Refused::Blocked(
                        "the merge state changed during the step".into(),
                    )));
                }
                // Pinned and journaled before the branch moves (PC-10): a step stopped from
                // here on finds it, and the pin keeps it reachable until it is paid.
                self.keep(&src, local, Some(&j.commit))?;
                rec.committing = Some(j.clone());
                write_work(dir, rec)?;
                #[cfg(test)]
                if until == Until::Journal {
                    return Err(TreeError::Invalid("stopped after the journal".into()));
                }
                let moved = self.move_branch(&src, &git_dir, local, j, &mut locks, None, until);
                match moved {
                    Ok(Ok(())) => {}
                    Ok(Err(why)) => {
                        // Never applied: the branch did not move. The changes are still in
                        // the tree; the journal and its pin go.
                        let _ = std::fs::remove_file(&staged);
                        rec.committing = None;
                        write_work(dir, rec)?;
                        return Ok(Err(Refused::Blocked(why)));
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&staged);
                        return Err(e);
                    }
                }
                #[cfg(test)]
                if until == Until::Locked {
                    // Killed holding both locks: they are left, as a dead process leaves them.
                    std::mem::forget(locks);
                    return Err(TreeError::Invalid("stopped holding the locks".into()));
                }
                let finished = self.finish_moved(&src, &git_dir, j, Some(&staged), &locks, until);
                let _ = std::fs::remove_file(&staged);
                finished?;
                drop(locks);
                j.commit.clone()
            }
        };
        // The exact commit selected must hold what was pushed and what is owed. The journal
        // stays until the debt replaces it: a check that fails leaves both.
        if let Some(why) = self.lacks_recorded(&src, &head, rec)? {
            return Ok(Err(Refused::Blocked(why)));
        }
        *committed = Some(head.clone());
        // Pinned, then owed, before any remote I/O (PC-10).
        if rec.pushed.as_deref() != Some(head.as_str()) {
            self.keep(&src, local, Some(&head))?;
            rec.pending = Some(head.clone());
        } else {
            rec.pending = None;
        }
        rec.committing = None;
        let mut archived_err = None;
        if merge_heads(&git_dir)?.is_none() {
            if let Some(m) = rec.merging.take() {
                rec.main = Some(m.base);
            }
            if let Err(e) = cleanup_archived(dir, rec) {
                archived_err = Some(e);
            }
        }
        format_errors = format::render_diagnostics(
            &mut rec.pending_format_archives,
            &mut rec.long_format_archives,
            format_errors,
        );
        if !format_errors.is_empty() {
            rec.format_errors = Some((head.clone(), format_errors));
        }
        write_work(dir, rec)?;
        if let Some(e) = archived_err {
            return Err(e);
        }
        let _ = self.git.output(&src, args(&["update-ref", "-d", &pin]));
        if until != Until::Push {
            return Ok(Ok(Done {
                commit,
                head,
                pushed: false,
            }));
        }
        match self.push_owed(dir, &src, file, branch, &head, rec).await? {
            Ok(pushed) => Ok(Ok(Done {
                commit,
                head,
                pushed,
            })),
            Err(r) => Ok(Err(r)),
        }
    }

    /// Push the commit that an owed round end already has, and commit nothing: what else
    /// the tree holds is the next writer's.
    pub(crate) async fn push_checkpoint(
        &self,
        dir: &Path,
        file: &TaskFile,
        head: &str,
    ) -> Result<std::result::Result<bool, Refused>> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        let out = self.push_committed(dir, file, head, &mut rec).await;
        let why = match &out {
            Ok(Ok(_)) if self.changed(&self.checkout, &rec.behind)?.is_empty() => None,
            // The next writer still has to hear what the round end refused.
            Ok(Ok(_)) => return out,
            Ok(Err(why)) => Some(why.to_string()),
            Err(e) => Some(format!("push failed: {e}")),
        };
        rec.held_at = why.as_ref().map(|_| crate::utc_now_stamp());
        rec.held = why.map(|why| single_line(&why, 2048));
        write_work(dir, &rec)?;
        out
    }

    async fn push_committed(
        &self,
        dir: &Path,
        file: &TaskFile,
        head: &str,
        rec: &mut WorkRecord,
    ) -> Result<std::result::Result<bool, Refused>> {
        let (Some(branch), Some(local)) = (file.branch.as_deref(), file.local()) else {
            return Err(TreeError::Invalid("not an implementor tree".into()));
        };
        let src = &self.checkout;
        if rec.branch.is_none() && rec.committing.is_none() {
            // No step has run in this place: it was removed and made anew since the commit.
            // Then only the forge can still have it, there or in what stands on it.
            let known = format!("{head}^{{commit}}");
            if let Some(tip) = self.origin_head(file, branch).await?
                && self.git.output(src, ["cat-file", "-e", &known])?.ok
                && self.holds(src, &tip, head)?
            {
                self.keep(src, local, None)?;
                return Ok(Ok(false));
            }
            return Ok(Err(Refused::Blocked(format!(
                "the tree was made anew, and the task's branch on the forge lacks {head}, which was committed for the owed round end"
            ))));
        }
        let at = self.rev(src, "HEAD")?;
        let why = match self.off_branch(src, local)? {
            Some(why) => Some(why),
            None if at != head => Some(format!(
                "HEAD is {at}, not {head}, which was committed for the owed round end"
            )),
            None if rec.committing.is_some() => Some("a commit is not finished".into()),
            None if rec.branch.as_deref() != Some(branch) => {
                Some("the journal is of another branch".into())
            }
            None => self.lacks_recorded(src, head, rec)?,
        };
        if let Some(why) = why {
            return Ok(Err(Refused::Blocked(why)));
        }
        let out = self.push_owed(dir, src, file, branch, head, rec).await?;
        if out.is_ok() {
            self.keep(src, local, None)?;
        }
        Ok(out)
    }

    /// Raw `git status --porcelain=v1 -z --untracked-files=all --no-renames` matching tree's
    /// cleanliness check (`clean_head`).
    pub(crate) fn raw_changed(&self, src: &Path) -> Result<Vec<u8>> {
        self.git.run_bytes_env(
            src,
            args(&[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ]),
            &[],
        )
    }

    /// `git status --porcelain -z` of every file.
    fn changed(&self, src: &Path, behind: &Behind) -> Result<Vec<u8>> {
        let mut a = args(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        a.extend(self.but_unedited(src, behind)?);
        self.git.run_bytes_env(src, a, &[])
    }

    /// The head, where a round end has nothing to commit on it.
    pub(crate) fn settled_head(&self, dir: &Path) -> Result<Option<String>> {
        let src = &self.checkout;
        let Some(git_dir) = self.git.checkout_git_dir(src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        if merge_heads(&git_dir)?.is_some()
            || !self.changed(src, &read_work(dir)?.behind)?.is_empty()
        {
            return Ok(None);
        }
        self.rev(src, "HEAD").map(Some)
    }

    /// The commit that the submodule at `path` stands at; none without a checkout there.
    fn stands_at(&self, src: &Path, path: &str) -> Result<Option<String>> {
        let at = src.join(path);
        match self.git.checkout_git_dir(&at)? {
            Some(_) => self.rev(&at, "HEAD").map(Some),
            None => Ok(None),
        }
    }

    /// Those of `behind` that nobody moved since. Another commit there is somebody's change.
    fn still_behind(&self, src: &Path, behind: &Behind) -> Result<Behind> {
        let mut still = Behind::new();
        for (path, at) in behind {
            if self.stands_at(src, path)?.as_ref() == Some(at) {
                still.insert(path.clone(), at.clone());
            }
        }
        Ok(still)
    }

    /// The submodules that the merge in the index moved or removed. Git leaves their
    /// directories where they were, and `add --all` would take the old commits from there.
    fn left_behind(&self, src: &Path) -> Result<Behind> {
        let out = self.git.run_bytes_env(
            src,
            args(&[
                "diff",
                "--cached",
                "--raw",
                "--no-renames",
                "--ignore-submodules=none",
                "-z",
                "HEAD",
                "--",
            ]),
            &[],
        )?;
        // `:<old mode> <new mode> <old> <new> <status>`, then the path.
        let fields: Vec<_> = crate::nul_paths(&out).collect();
        let mut left = Behind::new();
        for entry in fields.chunks(2) {
            let [meta, path] = entry else { continue };
            if !meta.starts_with(b":160000 ") {
                continue;
            }
            let path = std::str::from_utf8(path)
                .map_err(|_| TreeError::Invalid("a submodule's path is not UTF-8".into()))?;
            if let Some(at) = self.stands_at(src, path)? {
                left.insert(path.to_owned(), at);
            }
        }
        Ok(left)
    }

    /// Those of `behind` that the index still has. Of any other only an untracked directory is
    /// left, which undoing a merge would delete.
    fn still_pinned(&self, src: &Path, behind: &Behind) -> Result<Behind> {
        let mut pinned = Behind::new();
        for (path, at) in behind {
            let list = args(&["--literal-pathspecs", "ls-files", "-z", "--", path]);
            if !self.git.run_bytes_env(src, list, &[])?.is_empty() {
                pinned.insert(path.clone(), at.clone());
            }
        }
        Ok(pinned)
    }

    /// What `git status` needs to pass over the submodules of `behind`. One with edits in it,
    /// or with another pin staged than the head has, is still told.
    pub(crate) fn but_unedited(&self, src: &Path, behind: &Behind) -> Result<Vec<String>> {
        let mut unedited = vec![];
        for path in self.still_behind(src, behind)?.into_keys() {
            let status = args(&["status", "--porcelain", "-z", "--untracked-files=all"]);
            let edits = self.git.run_bytes_env(&src.join(&path), status, &[])?;
            let staged = args(&[
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--quiet",
                "--ignore-submodules=none",
                "HEAD",
                "--",
                &path,
            ]);
            if edits.is_empty() && self.git.output(src, staged)?.ok {
                unedited.push(path);
            }
        }
        Ok(all_but(unedited.iter()))
    }

    /// Stage every change in the private index of `env`. A submodule of `behind` keeps what
    /// the index has.
    fn stage_all(&self, src: &Path, env: &[(&str, &OsStr)], behind: &Behind) -> Result<()> {
        let mut a = args(&["add", "--all"]);
        a.extend(all_but(behind.keys()));
        self.git.run_env(src, a, env).map(drop)
    }

    /// Why `head` cannot carry the record: it lacks the commit on origin or the one owed.
    fn lacks_recorded(&self, src: &Path, head: &str, rec: &WorkRecord) -> Result<Option<String>> {
        for (what, at) in [("owed to origin", &rec.pending), ("on origin", &rec.pushed)] {
            if let Some(at) = at
                && !self.holds(src, head, at)?
            {
                return Ok(Some(format!(
                    "history rewritten: HEAD {head} lacks {at}, the commit {what}. Only Git can bring it back, which a turn does not have: report it with a `blocked` note"
                )));
            }
        }
        Ok(None)
    }

    /// Move the task branch from `j`'s parent to `j`, with both locks held: refused
    /// (`Ok(Err)`, nothing changed) with unmerged entries, a merge state other than exactly
    /// `j`'s, the branch no longer at `j`'s parent, or (`replay`, a recovery,
    /// with the submodules that are behind) a tree that no longer holds every path `j`
    /// changed. `HEAD.lock` is let go for the compare-and-set and taken again; HEAD no
    /// longer on the task branch then, or its lock busy, fails the step with the journal kept.
    #[allow(clippy::too_many_arguments)]
    fn move_branch(
        &self,
        src: &Path,
        git_dir: &Path,
        local: &str,
        j: &Journal,
        locks: &mut CheckoutLocks,
        replay: Option<&Behind>,
        until: Until,
    ) -> Result<std::result::Result<(), String>> {
        if until != Until::BeforeRepair && !j.settles && self.has_unmerged(src)? {
            return Ok(Err("the index has unmerged entries".into()));
        }
        let expected = (!j.merged.is_empty()).then(|| j.merged.clone());
        if until != Until::BeforeRepair && merge_heads(git_dir)? != expected {
            return Ok(Err("the merge state changed during the step".into()));
        }
        let head = self.rev(src, format!("refs/heads/{local}"))?;
        if head != j.parent {
            return Ok(Err(format!(
                "HEAD moved from {} during the commit",
                j.parent
            )));
        }
        if let Some(behind) = replay
            && !j.pins
            && !self.tree_holds(src, git_dir, j, behind)?
        {
            return Ok(Err("the tree no longer holds the commit's changes".into()));
        }
        // A replay staged without `HEAD.lock`: HEAD is verified now, under it.
        locks.keep_head(local)?;
        locks.release_head();
        let moved = self.git.output(
            src,
            args(&[
                "update-ref",
                "--create-reflog",
                "-m",
                "hgl-ai work: commit",
                &format!("refs/heads/{local}"),
                &j.commit,
                &j.parent,
            ]),
        )?;
        if !moved.ok {
            // Still at the parent: the ref was locked for a moment, not moved. Kept.
            if self.rev(src, format!("refs/heads/{local}"))? == j.parent {
                return Err(TreeError::Invalid(format!(
                    "the branch could not be moved ({}); the journal is kept",
                    self.diagnostic(&moved.stderr)
                )));
            }
            return Ok(Err(format!(
                "HEAD moved from {} during the commit",
                j.parent
            )));
        }
        #[cfg(test)]
        if until == Until::Ref {
            return Err(TreeError::Invalid("stopped after the branch moved".into()));
        }
        if !locks.retake_head()? {
            return Err(TreeError::Busy(
                "HEAD is locked by a running git after the branch moved; the journal is kept"
                    .into(),
            ));
        }
        if !locks.on_branch(local)? {
            return Err(TreeError::Invalid(
                "HEAD left the task branch while it moved; the journal is kept".into(),
            ));
        }
        Ok(Ok(()))
    }

    /// The branch is at `j`, HEAD on it, both locks held: `j`'s index is installed (when
    /// the index is still the one it was made from, by digest, and the merge state is still
    /// exactly `j`'s), then `j`'s own merge state removed (a `MERGE_AUTOSTASH` saved to the
    /// stash list first, as `git merge --quit` saves it). A merge state changed or gone, or
    /// an index changed, is someone else's: left.
    fn finish_moved(
        &self,
        src: &Path,
        git_dir: &Path,
        j: &Journal,
        staged: Option<&Path>,
        locks: &CheckoutLocks,
        until: Until,
    ) -> Result<()> {
        let _ = until;
        let as_made = file_hash(&git_dir.join("index"))? == j.index;
        if !(j.settles && as_made) && self.has_unmerged(src)? {
            return Ok(());
        }
        let merge = merge_heads(git_dir)?;
        let own_merge = !j.merged.is_empty() && merge.as_ref() == Some(&j.merged);
        let merge_as_made = own_merge || (j.merged.is_empty() && merge.is_none());
        if merge_as_made && as_made {
            let read = private_index(git_dir, "read");
            let new = match staged {
                Some(s) => s.to_path_buf(),
                None => {
                    self.git.run_env(
                        src,
                        args(&["read-tree", &j.commit]),
                        &[("GIT_INDEX_FILE", read.as_os_str())],
                    )?;
                    read.clone()
                }
            };
            let installed = locks.install(&new);
            let _ = std::fs::remove_file(&read);
            installed?;
        }
        if own_merge {
            self.save_autostash(src, git_dir)?;
            for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
                let _ = std::fs::remove_file(git_dir.join(f));
            }
        }
        #[cfg(test)]
        if until == Until::Installed {
            return Err(TreeError::Invalid("stopped after the index".into()));
        }
        Ok(())
    }

    /// Finish a journaled commit, both locks held and HEAD on the task branch. On the
    /// branch: its index and merge state are finished ([`Trees::finish_moved`]). At its
    /// parent: applied again ([`Trees::move_branch`], with every path it changed still in
    /// the tree) and finished, or left. It is owed in every case, and a HEAD lacking it is
    /// then refused as rewritten history. A lock busy with another git, HEAD leaving the
    /// branch while it moves, or an ancestry lookup that fails, fails the step and keeps the
    /// journal for the next one.
    #[allow(clippy::too_many_arguments)]
    fn finish_journal(
        &self,
        dir: &Path,
        src: &Path,
        git_dir: &Path,
        local: &str,
        j: &Journal,
        rec: &mut WorkRecord,
        locks: &mut CheckoutLocks,
        rules: &Rules,
    ) -> Result<()> {
        let head = self.rev(src, format!("refs/heads/{local}"))?;
        if head == j.commit {
            locks.keep_head(local)?;
        }
        match git_running(src, rules)? {
            None => {}
            Some(Refused::Busy(why)) => {
                return Err(TreeError::Busy(format!("{why}; the journal is kept")));
            }
            Some(why) => return Err(TreeError::Invalid(format!("{why}; the journal is kept"))),
        }
        if head == j.parent {
            check_archived(dir, rec)?;
        }
        // On the branch already, or applied again now from its parent.
        let on_branch = head == j.commit
            || (head == j.parent
                && self
                    .move_branch(
                        src,
                        git_dir,
                        local,
                        j,
                        locks,
                        Some(&rec.behind),
                        Until::Push,
                    )?
                    .is_ok());
        if on_branch {
            self.finish_moved(src, git_dir, j, None, locks, Until::Push)?;
        }
        // Every ancestry lookup the record needs succeeds before the journal goes.
        recover_owed(
            rec,
            j,
            |p| self.holds(src, &j.commit, p),
            |id| self.keep(src, local, Some(id)),
        )?;
        write_work(dir, rec)
    }

    /// Whether every path `j` changed is in the tree as `j` left it (staged in a private
    /// index from the worktree).
    fn tree_holds(&self, src: &Path, git_dir: &Path, j: &Journal, behind: &Behind) -> Result<bool> {
        let changed = self.git.run_bytes_env(
            src,
            args(&[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &j.parent,
                &j.commit,
                "--",
            ]),
            &[],
        )?;
        let paths: Vec<&[u8]> = crate::nul_paths(&changed)
            .filter(|p| !p.is_empty())
            .collect();
        let staged = private_index(git_dir, "holds");
        staging_copy(git_dir, &staged)?;
        let env = [
            ("GIT_INDEX_FILE", staged.as_os_str()),
            ("GIT_LITERAL_PATHSPECS", OsStr::new("1")),
        ];
        let out = (|| -> Result<bool> {
            self.stage_all(src, &env[..1], behind)?;
            for chunk in paths.chunks(PATH_BATCH) {
                let mut a: Vec<std::ffi::OsString> = args(&[
                    "diff",
                    "--cached",
                    "--quiet",
                    "--no-renames",
                    &j.commit,
                    "--",
                ])
                .into_iter()
                .map(Into::into)
                .collect();
                a.extend(chunk.iter().map(|p| os_path(p).into_os_string()));
                if !self.git.output_env(src, &a, &env)?.ok {
                    return Ok(false);
                }
            }
            Ok(true)
        })();
        let _ = std::fs::remove_file(&staged);
        out
    }

    /// Why HEAD is not on the tree's own branch, if it is not.
    pub(crate) fn off_branch(&self, src: &Path, local: &str) -> Result<Option<String>> {
        let on = self.git.output(src, ["symbolic-ref", "--quiet", "HEAD"])?;
        let label = |b: &str| single_line(b, MAX_LABEL);
        Ok(match on.stdout.trim().strip_prefix("refs/heads/") {
            Some(b) if b == local => None,
            Some(b) => Some(format!(
                "HEAD is on branch {}, not the tree's own {}",
                label(b),
                label(local)
            )),
            None => Some(format!(
                "HEAD is detached, not on the tree's own branch {}",
                label(local)
            )),
        })
    }

    /// Stage every change in `staged`, a private copy of the index (or `pins` alone, on
    /// `before`), check it, and make the
    /// commit object on `before` without moving any ref. `Ok(None)`: nothing to commit. The
    /// tree's own index is not touched; the copy is left for [`Trees::apply`].
    #[allow(clippy::too_many_arguments)]
    async fn prepare_commit(
        &self,
        src: &Path,
        dir: &Path,
        git_dir: &Path,
        staged: &Path,
        before: &str,
        merge: &[String],
        msg: &str,
        rules: &Rules,
        excluded: Option<std::collections::BTreeSet<Vec<u8>>>,
        pins: Option<&[Want]>,
        behind: &Behind,
        ignored: &[String],
        sizes: Option<&std::collections::BTreeSet<usize>>,
        format_record: Option<&mut WorkRecord>,
        format_errors: &mut String,
    ) -> Result<std::result::Result<Option<Journal>, Refused>> {
        let index_hash = file_hash(&git_dir.join("index"))?;
        let env = [("GIT_INDEX_FILE", staged.as_os_str())];
        if let Some(pins) = pins {
            if !merge.is_empty() {
                return Ok(Err(Refused::Blocked(
                    "a merge waits, and a pin's commit takes none".into(),
                )));
            }
            self.stage_pins(before, pins, &env)?;
        } else {
            staging_copy(git_dir, staged)?;
            self.stage_all(src, &env, behind)?;
        }
        let bared = self.bared(src, ignored)?;
        let repair = excluded.is_some();
        if !repair && !bared.is_empty() {
            let mut named = Named::default();
            for path in &bared {
                named.push(&String::from_utf8_lossy(path));
            }
            return Ok(Err(Refused::Bared(named)));
        }
        if let Some(mut paths) = excluded {
            paths.extend(bared);
            // Keep rejected and unresolved paths out of the old snapshot.
            // Use exact path bytes, never the bounded diagnostic labels.
            let _ = self.check_staged(src, before, merge, sizes, rules, &env, &mut paths)?;
            if let [theirs] = merge {
                paths.extend(self.only_merged(src, before, theirs, &env)?);
            }
            let paths: Vec<_> = paths.into_iter().collect();
            for chunk in paths.chunks(100) {
                let mut reset: Vec<std::ffi::OsString> =
                    args(&["--literal-pathspecs", "reset", "-q", before, "--"])
                        .into_iter()
                        .map(Into::into)
                        .collect();
                reset.extend(chunk.iter().map(|p| os_path(p).into_os_string()));
                self.git.run_env(src, reset, &env)?;
            }
        }
        let changed = !self
            .git
            .output_env(
                src,
                args(&["diff", "--cached", "--quiet", before, "--"]),
                &env,
            )?
            .ok;
        if !changed && (merge.is_empty() || repair) {
            return Ok(Ok(None));
        }
        let check = || {
            self.check_staged(
                src,
                before,
                merge,
                sizes,
                rules,
                &env,
                &mut Default::default(),
            )
        };
        if let Err(r) = check()? {
            return Ok(Err(r));
        }
        if let Some(rec) = format_record
            && self
                .format_staged(src, dir, git_dir, before, merge, &env, rec, format_errors)
                .await?
        {
            if let Err(r) = check()? {
                return Ok(Err(r));
            }
            if merge.is_empty()
                && self
                    .git
                    .output_env(src, ["diff", "--cached", "--quiet", before, "--"], &env)?
                    .ok
            {
                return Ok(Ok(None));
            }
        }
        let tree = self.git.run_env(src, args(&["write-tree"]), &env)?;
        let mut a = args(&["commit-tree", tree.trim(), "-p", before]);
        let merged = if repair { vec![] } else { merge.to_vec() };
        for p in &merged {
            a.extend(["-p".to_string(), p.clone()]);
        }
        let msg_file = git_dir.join("HGL_AI_WORK_MSG");
        let _ = std::fs::remove_file(&msg_file);
        write_new(&msg_file, msg.as_bytes())?;
        a.extend(["-F".to_string(), msg_file.display().to_string()]);
        let made = self.git.run(src, &a);
        let _ = std::fs::remove_file(&msg_file);
        let commit = made?.trim().to_string();
        crate::check_head(&commit)
            .map_err(|_| TreeError::Invalid("commit-tree printed no commit".into()))?;
        Ok(Ok(Some(Journal {
            commit,
            parent: before.to_string(),
            merged,
            index: index_hash,
            settles: false,
            pins: pins.is_some(),
        })))
    }

    /// The untracked files of `ignored`, or in a directory of it, that are ignored no more.
    fn bared(&self, src: &Path, ignored: &[String]) -> Result<Vec<Vec<u8>>> {
        if ignored.is_empty() {
            return Ok(vec![]);
        }
        let out = self.untracked(src)?;
        let was = |path: &[u8]| {
            let path = String::from_utf8_lossy(path);
            ignored
                .iter()
                .any(|i| *i == path || (i.ends_with('/') && path.starts_with(i.as_str())))
        };
        Ok(crate::nul_paths(&out)
            .filter(|path| was(path))
            // A repository of its own is named with a slash, and staged without.
            .map(|path| path.strip_suffix(b"/").unwrap_or(path).to_vec())
            .collect())
    }

    /// The local files and directories that an ignore rule matches. A directory that one
    /// matches ends in a slash and stands for all that is in it.
    fn ignored(&self, src: &Path) -> Result<Vec<String>> {
        let out = self.git.run_bytes_env(
            src,
            args(&[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=all",
            ]),
            &[],
        )?;
        Ok(crate::nul_paths(&out)
            .filter_map(|entry| entry.strip_prefix(b"!! "))
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    /// The staged paths that hold just what the merge of `theirs` made of them: nobody's
    /// own change.
    fn only_merged(
        &self,
        src: &Path,
        before: &str,
        theirs: &str,
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<Vec<u8>>> {
        let out = self.git.output(
            src,
            args(&[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                before,
                theirs,
            ]),
        )?;
        // 1 is a conflict, with its tree on the first line.
        let Some(tree) = out
            .stdout
            .lines()
            .next()
            .filter(|t| matches!(out.code, Some(0 | 1)) && crate::check_head(t).is_ok())
        else {
            return Ok(vec![]);
        };
        let changed = self.staged_paths(src, before, &[], env)?;
        let own = self.staged_paths(src, tree, &[], env)?;
        Ok(changed.into_iter().filter(|p| !own.contains(p)).collect())
    }

    /// The paths of the staged change against `base`.
    fn staged_paths(
        &self,
        src: &Path,
        base: &str,
        filter: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<std::collections::BTreeSet<Vec<u8>>> {
        let mut a = args(&["diff", "--cached", "--name-only", "--no-renames", "-z"]);
        a.extend(filter.iter().map(|f| f.to_string()));
        a.extend([base.to_string(), "--".to_string()]);
        let out = self.git.run_bytes_env(src, &a, env)?;
        Ok(crate::nul_paths(&out).map(<[u8]>::to_vec).collect())
    }

    /// The staged patch against `base`, and the path of each of its file sections. A
    /// typechange (`T`, a file to a symlink, say) is two sections of one path.
    fn staged_patch(
        &self,
        src: &Path,
        base: &str,
        env: &[(&str, &OsStr)],
    ) -> Result<(String, Vec<Vec<u8>>)> {
        let out = self.git.run_bytes_env(
            src,
            args(&[
                "diff",
                "--cached",
                "--name-status",
                "--no-renames",
                "-z",
                base,
                "--",
            ]),
            env,
        )?;
        let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
        let mut names = Vec::new();
        for pair in fields.chunks(2) {
            if let [status, path] = pair
                && !status.is_empty()
            {
                let n = if status.first() == Some(&b'T') { 2 } else { 1 };
                names.extend(std::iter::repeat_n(path.to_vec(), n));
            }
        }
        let diff = self.git.run_env(
            src,
            args(&[
                "diff",
                "--cached",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--no-renames",
                "--submodule=short",
                "--no-prefix",
                base,
                "--",
            ]),
            env,
        )?;
        let (_, sections) = added_lines(&diff);
        if sections != names.len() {
            return Err(TreeError::Invalid(format!(
                "the staged patch has {sections} file sections, its file list {}",
                names.len()
            )));
        }
        Ok((diff, names))
    }

    /// Whether `head` holds `commit` (is it or descends from it).
    /// A lookup that fails is an error, never "not held": what is owed is kept.
    pub(crate) fn holds(&self, src: &Path, head: &str, commit: &str) -> Result<bool> {
        if head == commit {
            return Ok(true);
        }
        let out = self
            .git
            .output(src, ["merge-base", "--is-ancestor", commit, head])?;
        match out.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            code => Err(TreeError::Git {
                args: "merge-base --is-ancestor".into(),
                code,
                stderr: self.diagnostic(&out.stderr),
            }),
        }
    }

    /// Keep the owed commit reachable (`refs/hgl-ai/owed/<local>`), or drop the ref when
    /// nothing is owed.
    pub(crate) fn keep(&self, src: &Path, local: &str, commit: Option<&str>) -> Result<()> {
        let r = format!("{OWED_REF}/{local}");
        match commit {
            Some(c) => self.git.run(src, args(&["update-ref", &r, c])).map(|_| ()),
            None => {
                let _ = self.git.output(src, args(&["update-ref", "-d", &r]))?;
                Ok(())
            }
        }
    }

    /// A merge's `MERGE_AUTOSTASH` saved to the stash list (as `git merge --quit` saves it),
    /// then removed: the edit it holds is kept, and a later autostashing merge can run.
    fn save_autostash(&self, src: &Path, git_dir: &Path) -> Result<()> {
        let p = git_dir.join("MERGE_AUTOSTASH");
        let oid = match crate::read_regular(&p) {
            Ok(t) => t.trim().to_string(),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(TreeError::io(&p, e)),
        };
        crate::check_head(&oid)
            .map_err(|_| TreeError::Invalid("MERGE_AUTOSTASH holds an invalid commit".into()))?;
        self.git
            .run(src, args(&["stash", "store", "-m", "autostash", &oid]))?;
        std::fs::remove_file(&p).map_err(|e| TreeError::io(&p, e))
    }

    /// Whether the tree's own index has unmerged entries.
    fn has_unmerged(&self, src: &Path) -> Result<bool> {
        let out = self
            .git
            .run_bytes_env(src, args(&["ls-files", "-u", "-z"]), &[])?;
        Ok(!out.is_empty())
    }

    /// Each path's `conflict-marker-size` attribute (default 7), by exact path bytes.
    fn marker_sizes(
        &self,
        src: &Path,
        paths: &[&[u8]],
        env: &[(&str, &OsStr)],
    ) -> Result<std::collections::HashMap<Vec<u8>, usize>> {
        let mut sizes = std::collections::HashMap::new();
        for chunk in paths.chunks(PATH_BATCH) {
            let mut a: Vec<std::ffi::OsString> =
                args(&["check-attr", "-z", "--cached", "conflict-marker-size", "--"])
                    .into_iter()
                    .map(Into::into)
                    .collect();
            a.extend(chunk.iter().map(|p| os_path(p).as_os_str().to_owned()));
            let out = self.git.run_bytes_env(src, &a, env)?;
            let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
            for f in fields.chunks(3) {
                if let [path, _, value] = f {
                    let n = std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|n| *n > 0)
                        .unwrap_or(7);
                    sizes.insert(path.to_vec(), n);
                }
            }
        }
        Ok(sizes)
    }

    /// The paths that the tree's own index has unmerged.
    fn unmerged(&self, src: &Path) -> Result<Vec<Vec<u8>>> {
        let out = self.git.run_bytes_env(
            src,
            args(&["diff", "--name-only", "--diff-filter=U", "-z"]),
            &[],
        )?;
        Ok(crate::nul_paths(&out).map(<[u8]>::to_vec).collect())
    }

    /// What tells the markers of the merge of `heads` into `ours`, with the `sizes` that it
    /// used where they are known.
    fn labels(
        &self,
        src: &Path,
        ours: &str,
        heads: &[String],
        sizes: Option<&std::collections::BTreeSet<usize>>,
    ) -> Result<Labels> {
        let mut bases = vec![];
        for head in heads {
            let out = self
                .git
                .output(src, ["merge-base", "--all", ours, head.as_str()])?;
            // 1: they have no commit in common.
            if !matches!(out.code, Some(0 | 1)) {
                return Err(TreeError::Git {
                    args: "merge-base --all".into(),
                    code: out.code,
                    stderr: self.diagnostic(&out.stderr),
                });
            }
            bases.extend(out.stdout.lines().map(|l| l.trim().to_string()));
        }
        Ok(Labels {
            heads: heads.to_vec(),
            bases,
            sizes: sizes.cloned(),
        })
    }

    /// The files with conflicts that the merge of `base` just wrote, from `tree`
    /// (`AUTO_MERGE`): no filter or encoding of the work tree hides a marker there, and a
    /// concurrent worktree edit cannot hide a conflicted file from the check.
    fn written_files(&self, src: &Path, base: &str, tree: &str) -> Result<Vec<Written>> {
        let labels = Labels {
            heads: vec![base.to_string()],
            bases: vec![],
            sizes: None,
        };
        let mut files = vec![];
        for paths in self.unmerged(src)?.chunks(PATH_BATCH) {
            let mut list = os_args(&["--literal-pathspecs", "ls-tree", "-z", tree, "--"]);
            list.extend(paths.iter().map(|p| os_path(p).into_os_string()));
            let listed = self.git.run_bytes_env(src, list, &[])?;
            // `<mode> <type> <object>\t<path>`. A file that the merge removed is not there.
            for entry in crate::nul_paths(&listed) {
                let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                    continue;
                };
                let meta = String::from_utf8_lossy(&entry[..tab]);
                let meta: Vec<&str> = meta.split(' ').collect();
                let [mode, "blob", object] = meta[..] else {
                    continue;
                };
                if !matches!(mode, "100644" | "100755") {
                    continue;
                }
                let blob = args(&["cat-file", "blob", object]);
                let sizes = self.git.read(src, &blob, |text| labels.written(text))?;
                if !sizes.is_empty() {
                    files.push(Written {
                        path: entry[tab + 1..].to_vec(),
                        mode: mode.to_string(),
                        object: object.to_string(),
                        sizes,
                    });
                }
            }
        }
        Ok(files)
    }

    /// The blob `object`, or none where it is too large to hold.
    fn small_blob(&self, src: &Path, object: &str) -> Result<Option<Vec<u8>>> {
        let size = self.git.run(src, args(&["cat-file", "-s", object]))?;
        if !size.trim().parse::<u64>().is_ok_and(|n| n <= MAX_LABELED) {
            return Ok(None);
        }
        let blob = args(&["cat-file", "blob", object]);
        self.git.run_bytes_env(src, blob, &[]).map(Some)
    }

    /// The object of each stage that the index has of each unmerged path: 1 the common base,
    /// 2 this branch, 3 main.
    fn stages(&self, src: &Path) -> Result<Stages> {
        let list = args(&["ls-files", "-u", "-z"]);
        let listed = self.git.run_bytes_env(src, list, &[])?;
        let mut stages = Stages::new();
        // `<mode> <object> <stage>\t<path>`
        for entry in crate::nul_paths(&listed) {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&entry[..tab]);
            let mut meta = meta.split(' ').skip(1);
            if let (Some(object), Some(stage)) = (meta.next(), meta.next()) {
                let of = stages.entry(entry[tab + 1..].to_vec()).or_default();
                of.insert(stage.to_string(), object.to_string());
            }
        }
        Ok(stages)
    }

    /// The objects of the common base and of main that the conflicts in `text`, which is
    /// `file`, were made from; none where they are not known. The base has none where both
    /// sides added the file.
    fn merged_sides(
        &self,
        src: &Path,
        base: &str,
        file: &Written,
        text: &[u8],
        labels: &Labels,
        stages: &Stages,
    ) -> Option<(Option<String>, String)> {
        let own = stages.get(&file.path)?;
        if let (Some(_), Some(theirs)) = (own.get("2"), own.get("3")) {
            return Some((own.get("1").cloned(), theirs.clone()));
        }
        // Both sides renamed the file: each new path has one stage, with the merged text. The
        // markers name the paths of the sides, and the old one keeps the base's stage. A
        // side's text can quote a marker, so each path is only looked for.
        let (common, theirs) = labels.paths(text, &file.sizes);
        let common = common.iter().find_map(|p| stages.get(*p)?.get("1"))?;
        let theirs = theirs?;
        let mut list = os_args(&["--literal-pathspecs", "ls-tree", "-z", base, "--"]);
        list.push(os_path(theirs).into_os_string());
        let listed = self.git.run_bytes_env(src, list, &[]).ok()?;
        crate::nul_paths(&listed).find_map(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t')?;
            let meta = String::from_utf8_lossy(&entry[..tab]);
            let object = meta.split_once(" blob ")?.1;
            (entry[tab + 1..] == *theirs).then(|| (Some(common.clone()), object.to_string()))
        })
    }

    /// Write `base` behind the separator of each conflict in `files`, in the checkout: a
    /// `===` line alone is not told from a heading's (hgl-ai#5056). The index keeps its
    /// unmerged entries. Nothing is changed where a file is too large or where the checkout
    /// copy no longer matches `merged` (hgl-ai#5681).
    #[allow(clippy::too_many_arguments)]
    fn label_separators(
        &self,
        dir: &Path,
        rec: &mut WorkRecord,
        src: &Path,
        git_dir: &Path,
        base: &str,
        merged: &str,
        files: &[Written],
    ) -> Result<Labeled> {
        if files.is_empty() {
            return Ok(Labeled::Done);
        }
        let labels = self.labels(src, "HEAD", &[base.to_string()], None)?;
        let stages = self.stages(src)?;
        let mut changed = vec![];
        for file in files {
            let too_large = || Ok(Labeled::TooLarge(whole(&file.path)));
            let Some(text) = self.small_blob(src, &file.object)? else {
                return too_large();
            };
            let sides = match self.merged_sides(src, base, file, &text, &labels, &stages) {
                None => None,
                Some((common, theirs)) => {
                    let common = match common {
                        Some(common) => self.small_blob(src, &common)?,
                        None => Some(vec![]),
                    };
                    let (Some(common), Some(theirs)) = (common, self.small_blob(src, &theirs)?)
                    else {
                        return too_large();
                    };
                    Some((common, theirs))
                }
            };
            let sides = sides.as_ref().map(|(c, t)| (c.as_slice(), t.as_slice()));
            let Some(text) = labels.separated(&text, &file.sizes, base, sides) else {
                continue;
            };
            let temp = private_index(git_dir, "label");
            let _ = std::fs::remove_file(&temp);
            write_new(&temp, &text)?;
            let mut hash = os_args(&["hash-object", "-w", "--no-filters", "--"]);
            hash.push(temp.clone().into_os_string());
            let object = self.git.run(src, hash);
            let _ = std::fs::remove_file(&temp);
            changed.push((file, object?.trim().to_string()));
        }
        if changed.is_empty() {
            return Ok(Labeled::Done);
        }
        // Build and journal the labeled tree first so crash recovery knows both trees, then
        // render and swap in bounded chunks without touching `src` until each file is checked.
        let stage = LabelStage::new(git_dir)?;
        let index = private_index(git_dir, "labels");
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        let made = (|| -> Result<String> {
            let read = args(&["read-tree", merged]);
            self.git.run_env(src, read, &env)?;
            for (file, object) in &changed {
                let mut info = std::ffi::OsString::from(format!("{},{object},", file.mode));
                info.push(os_path(&file.path));
                let mut update = os_args(&["update-index", "--cacheinfo"]);
                update.push(info);
                self.git.run_env(src, update, &env)?;
            }
            self.git.run_env(src, args(&["write-tree"]), &env)
        })();
        let _ = std::fs::remove_file(&index);
        let made = made?.trim().to_string();
        rec.merging.as_mut().expect("set above").labeled = Some(made.clone());
        write_work(dir, rec)?;

        const LABEL_CHUNK: usize = 64;
        for chunk in changed.chunks(LABEL_CHUNK) {
            let index = private_index(git_dir, "labels");
            let env = [("GIT_INDEX_FILE", index.as_os_str())];
            let checked_out = (|| -> Result<()> {
                let read = args(&["read-tree", merged]);
                self.git.run_env(src, read, &env)?;
                self.checkout_to(src, &env, &stage.expected, chunk)?;
                let read = args(&["read-tree", &made]);
                self.git.run_env(src, read, &env)?;
                self.checkout_to(src, &env, &stage.labeled, chunk)?;
                Ok(())
            })();
            let _ = std::fs::remove_file(&index);
            checked_out?;
            let paths: Vec<&[u8]> = chunk.iter().map(|(f, _)| f.path.as_slice()).collect();
            let res = replace_labeled_files(src, dir, rec, &stage, &paths);
            for (file, _) in chunk {
                let rel = os_path(&file.path);
                let _ = std::fs::remove_file(stage.expected.join(&rel));
                let _ = std::fs::remove_file(stage.labeled.join(&rel));
            }
            let res = res?;
            if !matches!(res, Labeled::Done) {
                return Ok(res);
            }
        }
        Ok(Labeled::Done)
    }

    /// Check out each path of `changed` from the private index in `env` into `dir`.
    fn checkout_to(
        &self,
        src: &Path,
        env: &[(&str, &OsStr)],
        dir: &Path,
        changed: &[(&Written, String)],
    ) -> Result<()> {
        let mut prefix = std::ffi::OsString::from("--prefix=");
        prefix.push(dir);
        prefix.push("/");
        for chunk in changed.chunks(PATH_BATCH) {
            let mut checkout = os_args(&["--literal-pathspecs", "checkout-index"]);
            checkout.push(prefix.clone());
            checkout.push("--".into());
            checkout.extend(chunk.iter().map(|(f, _)| os_path(&f.path).into_os_string()));
            self.git.run_env(src, checkout, env)?;
        }
        Ok(())
    }

    /// Each conflict marker in the staged files at `paths` that neither side of the merge
    /// has, with its line: read from the files, whatever their patch shows.
    #[allow(clippy::too_many_arguments)]
    fn new_markers(
        &self,
        src: &Path,
        base: &str,
        theirs: Option<&str>,
        labels: &Labels,
        paths: &[Vec<u8>],
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<(Vec<u8>, usize)>> {
        let names: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
        let sizes = self.marker_sizes(src, &names, env)?;
        let blob = |of: &str, path: &[u8]| {
            let mut name = std::ffi::OsString::from(of);
            name.push(os_path(path));
            [OsStr::new("cat-file").to_owned(), "blob".into(), name]
        };
        let mut found = vec![];
        for path in paths {
            // A repository put in the file's place is staged as a commit.
            if std::fs::symlink_metadata(src.join(os_path(path))).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let staged = self.git.run_bytes_env(src, blob(":0:", path), env)?;
            let staged = String::from_utf8_lossy(&staged);
            let size = sizes.get(path).copied().unwrap_or(7);
            let mut lines: Vec<(usize, &str)> = (1..)
                .zip(staged.lines())
                .filter(|(_, text)| is_marker(text, size) || labels.mark(text))
                .collect();
            for side in [Some(base), theirs].into_iter().flatten() {
                if lines.is_empty() {
                    break;
                }
                // A side without the file has none of its lines.
                let side = self
                    .git
                    .output(src, blob(&format!("{side}:"), path))?
                    .stdout;
                lines.retain(|(_, text)| !side.lines().any(|l| l == *text));
            }
            found.extend(lines.into_iter().map(|(line, _)| (path.clone(), line)));
        }
        Ok(found)
    }

    /// The staged change against `base`: hygiene files and lines, sizes, conflict markers.
    /// What a merge takes unchanged from its other side is not this branch's to answer for.
    /// `used` has the sizes of the merge's own markers, where they are known.
    #[allow(clippy::too_many_arguments)]
    fn check_staged(
        &self,
        src: &Path,
        base: &str,
        merge: &[String],
        used: Option<&std::collections::BTreeSet<usize>>,
        rules: &Rules,
        env: &[(&str, &OsStr)],
        excluded: &mut std::collections::BTreeSet<Vec<u8>>,
    ) -> Result<std::result::Result<(), Refused>> {
        let merging = !merge.is_empty();
        let theirs = match merge {
            [one] => Some(one.as_str()),
            _ => None,
        };
        let files = ["--diff-filter=AMT"];
        let mut changed = self.staged_paths(src, base, &files, env)?;
        if let Some(theirs) = theirs {
            let own = self.staged_paths(src, theirs, &files, env)?;
            changed.retain(|p| own.contains(p));
        }
        let (mut hygiene, mut size) = (Hits::default(), Named::default());
        let mut oversize = std::collections::BTreeSet::new();
        for p in &changed {
            let name = String::from_utf8_lossy(p);
            if let Some(rule) = rules.files.iter().find(|r| r.finds.is_match(&name)) {
                excluded.insert(p.clone());
                hygiene.push(rule, &name, None);
            }
            // A file's bytes; a gitlink's directory is no file.
            if let Ok(m) = std::fs::symlink_metadata(src.join(os_path(p)))
                && !m.is_dir()
                && m.len() > rules.max_file_bytes
            {
                excluded.insert(p.clone());
                size.push(&format!("{name} ({} bytes)", m.len()));
                oversize.insert(p.clone());
            }
        }
        // Every file section of the patch, in its order: section `i` is `names[i]`.
        let (diff, names) = self.staged_patch(src, base, env)?;
        let (mut added, _) = added_lines(&diff);
        // The paths whose lines both patches show. A `-diff` or binary one has none in them.
        let mut shown: std::collections::BTreeSet<Vec<u8>> = added
            .iter()
            .filter_map(|(i, _, _)| names.get(*i).cloned())
            .collect();
        if let Some(theirs) = theirs {
            let (diff, own_names) = self.staged_patch(src, theirs, env)?;
            let own: std::collections::HashSet<(&[u8], &str)> = added_lines(&diff)
                .0
                .into_iter()
                .filter_map(|(i, _, text)| Some((own_names.get(i)?.as_slice(), text)))
                .collect();
            let there: std::collections::HashSet<&[u8]> = own.iter().map(|(p, _)| *p).collect();
            shown.retain(|p| there.contains(p.as_slice()));
            added.retain(|(i, _, text)| {
                names
                    .get(*i)
                    .is_none_or(|name| own.contains(&(name.as_slice(), *text)))
            });
        }
        // In a merge, conflict markers of each path's own size (`conflict-marker-size`), and
        // those that the merge wrote: a file can be moved with its markers.
        let labels = self.labels(src, base, merge, used)?;
        let sizes = if merging {
            let mut sections: Vec<usize> = added.iter().map(|(i, _, _)| *i).collect();
            sections.dedup();
            let paths: Vec<&[u8]> = sections
                .iter()
                .filter_map(|i| names.get(*i).map(Vec::as_slice))
                .collect();
            self.marker_sizes(src, &paths, env)?
        } else {
            Default::default()
        };
        let mut markers = Named::default();
        for (i, line, text) in &added {
            let Some(path) = names.get(*i) else {
                return Err(TreeError::Invalid(
                    "the staged patch and its file list differ".into(),
                ));
            };
            let name = String::from_utf8_lossy(path);
            if let Some(rule) = rules.lines.iter().find(|r| r.finds.is_match(text)) {
                excluded.insert(path.clone());
                hygiene.push(rule, &name, Some(*line));
            }
            if merging
                && (is_marker(text, sizes.get(path).copied().unwrap_or(7)) || labels.mark(text))
            {
                excluded.insert(path.clone());
                markers.push(&format!("{name}:{line}"));
            }
        }
        if merging {
            // Git merges the text of a `-diff` path too, and a worker can move the file: every
            // changed path that a patch hides is read, conflicted or not. One over the size
            // limit is refused already, and can be more than the memory holds.
            shown.append(&mut oversize);
            let hidden: Vec<_> = changed.difference(&shown).cloned().collect();
            for (path, line) in self.new_markers(src, base, theirs, &labels, &hidden, env)? {
                markers.push(&format!("{}:{line}", String::from_utf8_lossy(&path)));
                excluded.insert(path);
            }
        }
        Ok(if !markers.is_empty() {
            Err(Refused::Conflict(markers))
        } else if !hygiene.items.is_empty() {
            Err(Refused::Hygiene(hygiene))
        } else if !size.is_empty() {
            Err(Refused::Size(size))
        } else {
            Ok(())
        })
    }

    /// The tip of origin's `main`, with its objects in the clone.
    pub(crate) async fn main_tip(&self) -> Result<String> {
        let src = &self.checkout;
        let main = "refs/heads/main";
        let listed = self
            .git
            .remote(src, args(&["ls-remote", "origin", main]))
            .await?;
        let tip = listed
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find_map(|(sha, name)| (name == main).then(|| sha.trim().to_string()))
            .ok_or_else(|| TreeError::Invalid("origin has no main".into()))?;
        crate::check_head(&tip)?;
        self.fetch_objects(&[main]).await?;
        Ok(tip)
    }

    /// The objects alone. The clone's own refs are tree's.
    async fn fetch_objects(&self, refs: &[&str]) -> Result<()> {
        let mut fetch = args(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--no-prune",
            "--no-prune-tags",
            "--no-recurse-submodules",
            "--refmap=",
            "origin",
        ]);
        fetch.extend(refs.iter().map(|name| name.to_string()));
        self.git.remote(&self.checkout, fetch).await?;
        Ok(())
    }

    /// Whether `base` is on origin's `main`: only such a commit is merged for a conflict.
    pub(crate) async fn on_main(&self, base: &str) -> Result<()> {
        let src = &self.checkout;
        let tip = self.main_tip().await?;
        if self.rev(src, base).is_ok_and(|b| b == base) && self.holds(src, &tip, base)? {
            return Ok(());
        }
        Err(TreeError::Invalid(format!(
            "the base {base} of the conflict is not on main at origin"
        )))
    }

    /// Whether `head` has a commit that origin's `main` lacks.
    pub(crate) async fn beyond_main(&self, head: &str) -> Result<bool> {
        let tip = self.main_tip().await?;
        Ok(!self.holds(&self.checkout, &tip, head)?)
    }

    /// The tree of a merge of `theirs` into `ours` under the options `config`, and whether it
    /// has no conflict. It changes nothing in the checkout.
    fn merge_tree(
        &self,
        src: &Path,
        config: &[&str],
        ours: &str,
        theirs: &str,
    ) -> Result<(bool, String)> {
        let merge = ["merge-tree", "--write-tree", "--no-messages", ours, theirs];
        let out = self.git.output(src, args(&[config, &merge].concat()))?;
        // 1 is a conflict, with its tree on the first line.
        let tree = out.stdout.lines().next().unwrap_or_default();
        if !matches!(out.code, Some(0 | 1)) || crate::check_head(tree).is_err() {
            let why = out.stderr.lines().find(|l| !l.trim().is_empty());
            return Err(TreeError::Git {
                args: "merge-tree".into(),
                code: out.code,
                stderr: self.diagnostic(why.unwrap_or("no tree")),
            });
        }
        Ok((out.code == Some(0), tree.to_owned()))
    }

    /// The untracked local files that a merge of `base` onto `head` would replace. The
    /// checkout is clean, so each is an ignored one, which Git overwrites without a word.
    fn in_the_way(&self, src: &Path, head: &str, base: &str) -> Result<Named> {
        let (_, tree) = self.merge_tree(src, &[], head, base)?;
        let added = self.git.run_bytes_env(
            src,
            args(&[
                "diff",
                "--name-only",
                "--no-renames",
                "--diff-filter=A",
                "-z",
                head,
                &tree,
                "--",
            ]),
            &[],
        )?;
        // What stands at each new path: a file on the way to it, or what has its name.
        let mut there = std::collections::BTreeSet::new();
        for path in crate::nul_paths(&added).map(os_path) {
            let mut at = PathBuf::new();
            for part in path.components() {
                at.push(part);
                match std::fs::symlink_metadata(src.join(&at)) {
                    Ok(m) if m.is_dir() && at != path => {}
                    Ok(_) => {
                        there.insert(at.into_os_string());
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => break,
                    Err(e) => return Err(TreeError::io(&src.join(&at), e)),
                }
            }
        }
        let mut named = Named::default();
        for chunk in there.into_iter().collect::<Vec<_>>().chunks(PATH_BATCH) {
            let mut a: Vec<std::ffi::OsString> =
                args(&["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
                    .into_iter()
                    .map(Into::into)
                    .collect();
            a.extend_from_slice(chunk);
            for path in crate::nul_paths(&self.git.run_bytes_env(src, &a, &[])?) {
                named.push(&String::from_utf8_lossy(path));
            }
        }
        Ok(named)
    }

    /// The untracked files that no rule ignores, each ended by a NUL.
    fn untracked(&self, src: &Path) -> Result<Vec<u8>> {
        let list = args(&["ls-files", "--others", "--exclude-standard", "-z"]);
        self.git.run_bytes_env(src, list, &[])
    }

    /// The untracked files after a merge into a clean checkout: ignored until then.
    fn no_longer_ignored(&self, src: &Path) -> Result<Option<Named>> {
        let out = self.untracked(src)?;
        let mut named = Named::default();
        for path in crate::nul_paths(&out) {
            named.push(&String::from_utf8_lossy(path));
        }
        Ok((!named.is_empty()).then_some(named))
    }

    /// The files that this branch and `base` both changed since they parted.
    pub(crate) fn both_changed(&self, base: &str) -> Result<Vec<String>> {
        let since = |range: String| {
            self.git.run_bytes_env(
                &self.checkout,
                args(&["diff", "--name-only", "--no-renames", "-z", &range, "--"]),
                &[],
            )
        };
        let (ours, theirs) = (
            since(format!("{base}...HEAD"))?,
            since(format!("HEAD...{base}"))?,
        );
        let ours: std::collections::BTreeSet<_> = crate::nul_paths(&ours).collect();
        Ok(crate::nul_paths(&theirs)
            .filter(|p| ours.contains(p))
            .map(whole)
            .collect())
    }

    /// Merge `base` into the checkout without a commit, or undo it where `purpose` cannot
    /// have it. Recorded first: a merge that no model was shown is undone, never committed.
    pub(crate) fn merge_main(&self, dir: &Path, base: &str, purpose: MergeFor) -> Result<Merged> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        self.merge_locked(dir, &mut rec, base, purpose, &|_| None)
    }

    /// [`Trees::merge_main`] for a conflict that was sent back. `stale` says why it is not
    /// one of a head. One that waits already, or a base that the branch has, is no new merge.
    pub(crate) fn merge_conflict(
        &self,
        dir: &Path,
        base: &str,
        stale: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Merged> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        self.merge_locked(dir, &mut rec, base, MergeFor::SentBack, stale)
    }

    /// [`Trees::merge_main`] and [`Trees::merge_conflict`] under the work lock.
    fn merge_locked(
        &self,
        dir: &Path,
        rec: &mut WorkRecord,
        base: &str,
        purpose: MergeFor,
        stale: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Merged> {
        let src = &self.checkout;
        let Some(git_dir) = self.git.checkout_git_dir(src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        let head = self.rev(src, "HEAD")?;
        if self.holds(src, &head, base)? {
            return Ok(Merged::Yes);
        }
        if let Some(op) = operation(&git_dir) {
            let own = rec.merging.is_some() && op == "merge";
            return Ok(if own {
                Merged::Yes
            } else {
                Merged::No(format!("a {op} is in progress"))
            });
        }
        // Somebody else's Git does not take the work lock. It cannot move the branch without
        // this one, which `git merge --no-commit` does not need.
        let Some(lock) = MarkedLock::take(&git_dir, "HEAD.lock")? else {
            return Ok(Merged::No("HEAD is locked by a running git".into()));
        };
        let head = self.rev(src, "HEAD")?;
        if let Some(why) = stale(&head) {
            return Ok(Merged::Stale(why));
        }
        // Undoing the merge must not take anybody's work.
        if !self.uncommitted(src, &rec.behind)?.is_empty() {
            return Ok(Merged::No(
                "the checkout holds changes without a commit".into(),
            ));
        }
        // Nothing is merged yet: a check that fails is a reason not to.
        let lost = match self.in_the_way(src, &head, base) {
            Ok(lost) if lost.is_empty() => None,
            Ok(lost) => Some(format!("it would overwrite ignored local files: {lost}")),
            Err(e) => Some(self.diagnostic(&e.to_string())),
        };
        if let Some(why) = lost {
            return Ok(Merged::No(why));
        }
        let ignored = self.ignored(src)?;
        rec.merging = Some(Merging {
            base: base.to_string(),
            tree: None,
            shown: false,
            accepted: false,
            undoing: false,
            restoring: None,
            head: Some(head),
            labeled: None,
            dirty: BTreeSet::new(),
            ignored: vec![],
            sizes: None,
        });
        write_work(dir, rec)?;
        let out = self.git.output(
            src,
            args(&[
                "-c",
                "merge.conflictStyle=diff3",
                "-c",
                "rerere.enabled=false",
                "merge",
                "--quiet",
                "--no-commit",
                "--no-ff",
                "--no-autostash",
                base,
            ]),
        )?;
        let not = if merge_heads(&git_dir)?.as_deref() != Some(&[base.to_string()]) {
            let why = out.stderr.lines().find(|l| !l.trim().is_empty());
            Merged::No(self.diagnostic(why.unwrap_or("git merge failed")))
        } else {
            if purpose == MergeFor::Follow {
                // The caller needs exact unmerged names, including submodules,
                // before cleanup. No model will see the conflict markers.
                if !out.ok && (out.code != Some(1) || !self.has_unmerged(src)?) {
                    return Err(TreeError::Git {
                        args: "merge".into(),
                        code: out.code,
                        stderr: self.diagnostic(&out.stderr),
                    });
                }
                return Ok(Merged::Yes);
            }
            let conflicts = self.conflicts(src)?;
            if purpose == MergeFor::Ready && !conflicts.is_empty() {
                let mut named = Named::default();
                conflicts.iter().for_each(|c| named.push(&c.path));
                Merged::No(format!("it conflicts in {named}"))
            } else if let Some(pin) = conflicts.iter().find(|c| c.pin) {
                Merged::No(format!("both sides moved the submodule {}", pin.path))
            } else if purpose != MergeFor::SentBack
                && let Some(shown) = self.no_longer_ignored(src)?
            {
                // The round end would commit them.
                Merged::No(format!("it no longer ignores local files: {shown}"))
            } else {
                let mut behind = self.still_behind(src, &rec.behind)?;
                behind.extend(self.left_behind(src)?);
                let merged = if conflicts.is_empty() {
                    None
                } else {
                    Some(self.merged_tree(src, &git_dir, base)?)
                };
                let files = match &merged {
                    Some(merged) => self.written_files(src, base, merged)?,
                    None => vec![],
                };
                let labeled = match &merged {
                    Some(merged) => {
                        self.label_separators(dir, rec, src, &git_dir, base, merged, &files)?
                    }
                    None => Labeled::Done,
                };
                match labeled {
                    Labeled::TooLarge(path) => {
                        let most = MAX_LABELED >> 20;
                        Merged::No(format!(
                            "the conflict in {path} is in a file over {most} MiB, too large to mark"
                        ))
                    }
                    Labeled::Changed(path) => Merged::No(format!(
                        "the conflicted file {path} changed while labeling conflict separators"
                    )),
                    Labeled::Done => {
                        let tree = self.work_tree(src, &git_dir, &behind)?;
                        let sizes = files.into_iter().flat_map(|f| f.sizes).collect();
                        rec.behind = behind;
                        let merging = rec.merging.as_mut().expect("set above");
                        merging.tree = Some(tree);
                        merging.sizes = Some(sizes);
                        if !conflicts.is_empty() {
                            merging.ignored = ignored;
                        }
                        write_work(dir, rec)?;
                        return Ok(Merged::Yes);
                    }
                }
            }
        };
        drop(lock);
        self.undo_merge(dir, rec, true)?;
        Ok(not)
    }

    /// Record whether a model was shown the waiting merge, and whether its run ended well.
    /// Returns what was recorded before.
    pub(crate) fn mark_merge(
        &self,
        dir: &Path,
        (shown, accepted): (bool, bool),
    ) -> Result<(bool, bool)> {
        if read_work(dir)?.merging.is_none() {
            return Ok((false, false));
        }
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        let Some(m) = &mut rec.merging else {
            return Ok((false, false));
        };
        let before = (m.shown, m.accepted);
        (m.shown, m.accepted) = (shown, accepted);
        write_work(dir, &rec)?;
        Ok(before)
    }

    /// Undo the role's merge where nobody has worked on it: before a run was shown it, or
    /// with its own paths still as the merge left them and no run that accepted that. A merge
    /// whose commit is in the journal stays: the next step finishes that commit, and can do
    /// so only in this merge ([`Trees::finish_journal`]).
    pub(crate) fn drop_merge(&self, dir: &Path) -> Result<()> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        let Some(m) = rec.merging.as_ref().filter(|_| rec.committing.is_none()) else {
            return Ok(());
        };
        let must = !m.shown || m.undoing || m.restoring.is_some();
        if must || !m.accepted {
            self.undo_merge(dir, &mut rec, must)?;
        }
        Ok(())
    }

    /// Put `file` back as the role's waiting merge left it, or undo that merge and begin it
    /// again (hgl-ai#4572). A model asks for it, so the merge stays shown. Returns the
    /// conflicts of the merge.
    ///
    /// All of it is under the work lock, so a round end comes before or after it. It waits
    /// for no other step, and changes nothing once `wanted` says no.
    pub(crate) fn merge_again(
        &self,
        dir: &Path,
        file: Option<&str>,
        wanted: impl Fn() -> bool,
    ) -> Result<Vec<Conflict>> {
        let src = &self.checkout;
        let _lock = WorkLock::take(dir, Duration::ZERO)?;
        let mut rec = read_work(dir)?;
        let Some(git_dir) = self.git.checkout_git_dir(src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        let heads = merge_heads(&git_dir)?;
        let waits = rec.merging.as_ref().filter(|m| {
            rec.committing.is_none() && heads.as_deref() == Some(std::slice::from_ref(&m.base))
        });
        let Some((base, tree)) = waits.and_then(|m| Some((m.base.clone(), m.tree.clone()?))) else {
            return Err(TreeError::Invalid(
                "no merge of the role waits in this checkout".into(),
            ));
        };
        // Git keeps the objects for a while: a person can still get at what goes here.
        let before = self
            .work_tree(src, &git_dir, &rec.behind)
            .unwrap_or_else(|e| format!("not kept ({e})"));
        tracing::warn!(?file, %base, "merge-again: the files before it are tree {before}");
        if let Some(file) = file {
            self.put_back(src, &tree, file, wanted)?;
            return self.conflicts(src);
        }
        still(wanted)?;
        if let Some(merging) = &mut rec.merging {
            merging.undoing = true;
        }
        self.undo_merge(dir, &mut rec, true)?;
        let not = match self.merge_locked(dir, &mut rec, &base, MergeFor::SentBack, &|_| None) {
            Ok(Merged::Yes) => None,
            Ok(Merged::No(why) | Merged::Stale(why)) => Some(why),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = not {
            return Err(TreeError::Invalid(format!(
                "the merge of {base} was undone and did not begin again: {why}"
            )));
        }
        if let Some(merging) = &mut rec.merging {
            merging.shown = true;
        }
        write_work(dir, &rec)?;
        self.conflicts(src)
    }

    /// Write `file` as `tree` has it. The index keeps its unmerged entries.
    fn put_back(
        &self,
        src: &Path,
        tree: &str,
        file: &str,
        wanted: impl Fn() -> bool,
    ) -> Result<()> {
        let file = file.strip_prefix("./").unwrap_or(file);
        let listed = self.git.run_bytes_env(
            src,
            args(&["--literal-pathspecs", "ls-tree", "-z", tree, "--", file]),
            &[],
        )?;
        // `<mode> <type> <object>\t<path>`: this very path, and no directory or submodule.
        let there = crate::nul_paths(&listed).any(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t');
            tab.is_some_and(|tab| {
                entry[tab + 1..] == *file.as_bytes()
                    && entry[..tab].split(|b| *b == b' ').nth(1) == Some(&b"blob"[..])
            })
        });
        if !there {
            return Err(TreeError::Invalid(format!(
                "the merge left no file {}: name one by its path from the root of the checkout",
                single_line(file, MAX_LABEL)
            )));
        }
        if let Some(path) = obstacle(src, Path::new(file))? {
            return Err(TreeError::Invalid(format!(
                "{} is in the way of the file, and nothing was changed: move it away first",
                single_line(&path, MAX_LABEL)
            )));
        }
        let source = format!("--source={tree}");
        // Last of all: the checks before it run Git, and take their time.
        still(wanted)?;
        self.git.run(
            src,
            args(&[
                "--literal-pathspecs",
                "restore",
                "--quiet",
                &source,
                "--worktree",
                "--",
                file,
            ]),
        )?;
        Ok(())
    }

    /// Undo the role's merge. Only its own files go ([`Trees::undo_files`]), but for a model
    /// that asked for the merge afresh. With `must`, a merge that nobody was shown is left as
    /// it is where the branch moved since it began; without `must`, a shown merge that was
    /// touched or moved stays untouched.
    fn undo_merge(&self, dir: &Path, rec: &mut WorkRecord, must: bool) -> Result<()> {
        let src = &self.checkout;
        let Some(git_dir) = self.git.checkout_git_dir(src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        // No commit moves the branch from here, so `git reset`, which writes HEAD, cannot run.
        let Some(_head) = MarkedLock::take(&git_dir, "HEAD.lock")? else {
            let why = "HEAD is locked by a running git; the merge of main was not undone";
            return Err(TreeError::Busy(why.into()));
        };
        let now = self.rev(src, "HEAD")?;
        let Some(m) = &mut rec.merging else {
            return Ok(());
        };
        if !must {
            let same_merge = m.tree.is_some()
                && merge_heads(&git_dir)?.as_deref() == Some(std::slice::from_ref(&m.base))
                && m.head.as_deref().is_none_or(|head| head == now);
            if !same_merge {
                return Ok(());
            }
        }
        if !m.shown
            && let Some(began) = m.head.as_ref().filter(|head| **head != now)
        {
            let why = format!(
                "the branch moved from {began} to {now} in a merge of main that the role began, and nothing in the checkout was changed or undone"
            );
            if operation(&git_dir).is_some() || !self.uncommitted(src, &rec.behind)?.is_empty() {
                return Err(TreeError::Invalid(why));
            }
            // Whoever moved it left nothing of the merge.
            cleanup_archived(dir, rec)?;
            rec.merging = None;
            return write_work(dir, rec);
        }
        let undone = if m.undoing {
            write_work(dir, rec)?;
            self.git
                .run(src, args(&["read-tree", "--reset", "-u", "HEAD"]))?;
            self.git.run(src, args(&["clean", "--quiet", "-ffd"]))?;
            true
        } else {
            self.undo_files(dir, &git_dir, rec, must)?
        };
        if !undone {
            return Ok(());
        }
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            match std::fs::remove_file(git_dir.join(f)) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(TreeError::io(&git_dir.join(f), e));
                }
                _ => {}
            }
        }
        cleanup_archived(dir, rec)?;
        rec.merging = None;
        write_work(dir, rec)
    }

    /// Put back what the merge that waits changes, and nothing else. With `must`, a file of it
    /// that is neither as HEAD has it nor as the merge wrote it, in the checkout or in the
    /// index, or an obstacle where a file to put back belongs, is an error. Without `must`,
    /// the merge goes only while every path of it is still as the merge left it, with no
    /// obstacle in its way; otherwise it stays and `Ok(false)` is returned. The index is
    /// locked from the first check until the new one is in its place. Nobody can lock the
    /// checkout, so each file is moved aside and looked at again before it goes ([`Aside`]),
    /// and none is written over.
    fn undo_files(
        &self,
        dir: &Path,
        git_dir: &Path,
        rec: &mut WorkRecord,
        must: bool,
    ) -> Result<bool> {
        let src = self.checkout.as_path();
        let Some(m) = &rec.merging else {
            return Ok(false);
        };
        let base = m.base.clone();
        let restoring = m.restoring.clone();
        let Some(_index) = MarkedLock::take(git_dir, "index.lock")? else {
            let why = "the index is locked by a running git; the merge of main was not undone";
            return Err(TreeError::Busy(why.into()));
        };
        let merged = self.merged_tree(src, git_dir, &base)?;
        // `<mode> <object> <stage>\t<path>`
        let stages = self
            .git
            .run_bytes_env(src, args(&["ls-files", "-u", "-z"]), &[])?;
        let mut touched = self.changed_paths(src, &["HEAD", &merged])?;
        let mut pins = BTreeSet::new();
        for entry in crate::nul_paths(&stages) {
            let Some(path) = entry.splitn(2, |b| *b == b'\t').nth(1) else {
                continue;
            };
            touched.insert(path.to_vec());
            if entry.starts_with(b"160000 ") {
                pins.insert(path);
            }
        }

        reconcile_archived_links(dir, rec)?;
        let archived_init = rec.archived.clone();
        let mut aside = Aside::new_with_archived(src, dir, restoring, &archived_init)?;
        if rec.merging.as_ref().is_some_and(|m| m.restoring.is_some()) {
            let pre_dirty = aside.mismatched_restoring(&touched)?;
            let mut changed = false;
            if let Some(m) = &mut rec.merging {
                for p in &pre_dirty {
                    changed |= m.dirty.insert(path_key(p));
                }
            }
            if changed {
                write_work(dir, rec)?;
            }
        }
        let mut restored_dirty = BTreeSet::new();
        let gave = give_back_recorded(&aside, dir, rec, &touched, &mut restored_dirty);
        if !restored_dirty.is_empty() {
            let mut changed = false;
            if let Some(m) = &mut rec.merging {
                for p in &restored_dirty {
                    changed |= m.dirty.insert(path_key(p));
                }
            }
            if changed {
                if gave.is_ok() {
                    write_work(dir, rec)?;
                } else {
                    let _ = write_work(dir, rec);
                }
            }
        }
        gave?;
        check_archived(dir, rec)?;
        // Before the tree below: a later change differs from one of the two.
        aside.look(&touched)?;
        let Some(m) = &rec.merging else {
            return Ok(false);
        };
        let behind = &rec.behind;
        let pins: Vec<_> = pins.into_iter().collect();
        let now = self.work_tree_at(src, git_dir, behind, &pins)?;
        let mut changed = self.changed_paths(src, &["HEAD", &now])?;
        changed.retain(|p| touched.contains(p));
        let mut edited = match (&m.labeled, &m.tree) {
            (Some(labeled), Some(_)) => self.changed_paths(src, &[labeled, &now])?,
            (Some(labeled), None) => {
                let mut diff = self.changed_paths(src, &[&merged, &now])?;
                let after = self.changed_paths(src, &[labeled, &now])?;
                diff.retain(|p| after.contains(p));
                diff
            }
            (None, _) => self.changed_paths(src, &[&merged, &now])?,
        };
        if must {
            edited.retain(|p| changed.contains(p));
        } else {
            edited.retain(|p| touched.contains(p));
        }
        // The index can hold another version than the checkout. Its unmerged entries are the
        // merge's.
        let staged = |tree: &str| self.changed_paths(src, &["--cached", "--diff-filter=u", tree]);
        let theirs = staged(&merged)?;
        if must {
            let ours = staged("HEAD")?;
            edited.extend(
                ours.intersection(&theirs)
                    .filter(|p| touched.contains(*p))
                    .cloned(),
            );
        } else {
            edited.extend(theirs.into_iter().filter(|p| touched.contains(p)));
        }
        let dirty_paths: Vec<&[u8]> = touched
            .iter()
            .filter(|p| !edited.contains(*p) && m.dirty.contains(&path_key(p)))
            .map(Vec::as_slice)
            .collect();
        if !dirty_paths.is_empty() {
            let head_prints = if must {
                Some(self.regular_tree_prints(src, git_dir, "HEAD", &dirty_paths)?)
            } else {
                None
            };
            let merged_prints = if m.labeled.is_none() || m.tree.is_none() {
                Some(self.regular_tree_prints(src, git_dir, &merged, &dirty_paths)?)
            } else {
                None
            };
            let labeled_prints = if let Some(labeled) = &m.labeled {
                Some(self.regular_tree_prints(src, git_dir, labeled, &dirty_paths)?)
            } else {
                None
            };
            for p in dirty_paths {
                let current = aside.prints.get(&path_key(p)).cloned();
                let matches = |prints: &Option<BTreeMap<Vec<u8>, Option<String>>>| {
                    prints
                        .as_ref()
                        .and_then(|map| map.get(p))
                        .is_some_and(|want| *want == current)
                };
                let trees = [&head_prints, &merged_prints, &labeled_prints];
                if !trees.into_iter().any(matches) {
                    edited.insert(p.to_vec());
                }
            }
        }
        // What HEAD has of the merge's files: `<mode> <type> <object>\t<path>`.
        let mut home = BTreeMap::new();
        let listed = args(&["ls-tree", "-r", "-z", "HEAD"]);
        let listed = self.git.run_bytes_env(src, listed, &[])?;
        for entry in crate::nul_paths(&listed) {
            let mut parts = entry.splitn(2, |b| *b == b'\t');
            let (Some(what), Some(path)) = (parts.next(), parts.next()) else {
                continue;
            };
            if touched.contains(path) {
                let what = String::from_utf8_lossy(what);
                let what: Vec<_> = what.split(' ').collect();
                let [mode, _, object] = what[..] else {
                    return Err(TreeError::Invalid("git listed no tree of HEAD".into()));
                };
                home.insert(path.to_vec(), format!("{mode},{object},"));
            }
        }
        // Another file can stand where a directory of theirs belongs, or under their name.
        let dirs: BTreeSet<_> = home.keys().flat_map(|p| parents(p)).collect();
        for listed in [
            args(&["ls-files", "-z"]),
            args(&["ls-tree", "-r", "--name-only", "-z", &now]),
        ] {
            let listed = self.git.run_bytes_env(src, listed, &[])?;
            edited.extend(
                crate::nul_paths(&listed)
                    .filter(|p| !touched.contains(*p))
                    .filter(|p| dirs.contains(p) || parents(p).any(|dir| home.contains_key(dir)))
                    .map(<[u8]>::to_vec),
            );
        }
        if !edited.is_empty() {
            return if must {
                Err(not_undone(&edited))
            } else {
                Ok(false)
            };
        }
        tracing::warn!(%base, "a merge is undone: the files before it are tree {now}");

        let new = private_index(git_dir, "undo");
        let undone = (|| -> Result<()> {
            staging_copy(git_dir, &new)?;
            self.stage_home(src, &new, &touched, &home)?;
            if let Some(m) = &mut rec.merging {
                m.restoring = Some(aside.prints.clone());
            }
            write_work(dir, rec)?;
            let late = aside.take(&changed)?;
            if !late.is_empty() {
                let mut mismatched = BTreeSet::new();
                let gave = give_back_recorded(&aside, dir, rec, &touched, &mut mismatched);
                if let Some(m) = &mut rec.merging {
                    for p in &mismatched {
                        m.dirty.insert(path_key(p));
                    }
                    if gave.is_ok() {
                        m.restoring = None;
                    }
                }
                if gave.is_ok() {
                    write_work(dir, rec)?;
                } else if !mismatched.is_empty() {
                    let _ = write_work(dir, rec);
                }
                gave?;
                return Err(not_undone(&late));
            }
            if let Err(e) = self.write_home(&aside, &new, &now, &changed) {
                let mut mismatched = BTreeSet::new();
                if let Err(kept) = give_back_recorded(&aside, dir, rec, &touched, &mut mismatched) {
                    tracing::warn!("{kept}");
                }
                if !mismatched.is_empty() {
                    if let Some(m) = &mut rec.merging {
                        for p in &mismatched {
                            m.dirty.insert(path_key(p));
                        }
                    }
                    let _ = write_work(dir, rec);
                }
                return Err(e);
            }
            // Whoever had one open can have written to it until now.
            let taken: BTreeSet<_> = rec.archived.keys().cloned().collect();
            let mut late = aside.discard(
                &changed,
                &|name| taken.contains(name),
                &mut |name, entry| set_archived_entry(dir, rec, name, entry),
            )?;
            let mut mismatched = BTreeSet::new();
            let gave = give_back_recorded(&aside, dir, rec, &touched, &mut mismatched);
            if !mismatched.is_empty() {
                if let Some(m) = &mut rec.merging {
                    for p in &mismatched {
                        m.dirty.insert(path_key(p));
                    }
                }
                if gave.is_ok() {
                    write_work(dir, rec)?;
                } else {
                    let _ = write_work(dir, rec);
                }
            }
            gave?;
            // Nor may another file have come where HEAD has none.
            late.extend(aside.taken(touched.iter().filter(|p| !home.contains_key(*p)))?);
            if !late.is_empty() {
                return Err(TreeError::Invalid(format!(
                    "somebody changed files of a merge of main while the role undid it, and it is not wholly undone: {}",
                    named(&late)
                )));
            }
            let index = git_dir.join("index");
            std::fs::rename(&new, &index).map_err(|e| TreeError::io(&index, e))
        })();
        if undone.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        undone.map(|()| true)
    }

    /// Compute rendered worktree [`Prints`] (raw bytes and exact executable mask) of `paths`
    /// from `tree`, returning `None` for any path absent from `tree` and omitting non-regular
    /// entries.
    fn regular_tree_prints(
        &self,
        src: &Path,
        git_dir: &Path,
        tree: &str,
        paths: &[&[u8]],
    ) -> Result<BTreeMap<Vec<u8>, Option<String>>> {
        let mut out: BTreeMap<Vec<u8>, Option<String>> =
            paths.iter().map(|p| (p.to_vec(), None)).collect();
        let mut present = Vec::new();
        for chunk in paths.chunks(PATH_BATCH) {
            let mut list = os_args(&["--literal-pathspecs", "ls-tree", "-r", "-z", tree, "--"]);
            list.extend(chunk.iter().map(|p| os_path(p).into_os_string()));
            let listed = self.git.run_bytes_env(src, list, &[])?;
            for entry in crate::nul_paths(&listed) {
                let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                    continue;
                };
                let path = &entry[tab + 1..];
                for dir in parents(path) {
                    out.remove(dir);
                }
                if !out.contains_key(path) {
                    continue;
                }
                let meta = String::from_utf8_lossy(&entry[..tab]);
                let meta: Vec<&str> = meta.split(' ').collect();
                if let [mode, "blob", oid] = meta[..]
                    && matches!(mode, "100644" | "100755")
                {
                    present.push((path.to_vec(), mode == "100755", oid.to_string()));
                } else {
                    out.remove(path);
                }
            }
        }
        if present.is_empty() {
            return Ok(out);
        }
        let exec_mode = if present.iter().any(|(_, exec, _)| *exec) {
            default_exec_mode(git_dir)?
        } else {
            0
        };
        for (path, is_exec, oid) in present {
            let mut path_arg = std::ffi::OsString::from("--path=");
            path_arg.push(os_path(&path));
            let cmd = [
                std::ffi::OsString::from(format!("--attr-source={tree}")),
                std::ffi::OsString::from("cat-file"),
                std::ffi::OsString::from("--filters"),
                path_arg,
                std::ffi::OsString::from(oid),
            ];
            let mode = if is_exec { exec_mode } else { 0 };
            let print = self
                .git
                .read(src, &cmd, |r| aside::stream_print_reader(r, mode))?;
            out.insert(path, Some(print));
        }
        Ok(out)
    }

    /// Set the paths `touched`, and no other, in the private index `index` to what HEAD has
    /// of them (`home`).
    fn stage_home(
        &self,
        src: &Path,
        index: &Path,
        touched: &BTreeSet<Vec<u8>>,
        home: &BTreeMap<Vec<u8>, String>,
    ) -> Result<()> {
        let all: Vec<_> = touched.iter().collect();
        self.on_paths(src, index, &["update-index", "--force-remove", "--"], &all)?;
        for chunk in home.iter().collect::<Vec<_>>().chunks(100) {
            let mut a: Vec<std::ffi::OsString> = vec!["update-index".into(), "--add".into()];
            for (path, what) in chunk {
                let mut entry = std::ffi::OsString::from(what);
                entry.push(os_path(path));
                a.extend(["--cacheinfo".into(), entry]);
            }
            let env = [("GIT_INDEX_FILE", index.as_os_str())];
            self.git.run_env(src, a, &env)?;
        }
        Ok(())
    }

    /// Run the git command `words` on `paths` with the private index `index`.
    fn on_paths(&self, src: &Path, index: &Path, words: &[&str], paths: &[&Vec<u8>]) -> Result<()> {
        for chunk in paths.chunks(100) {
            let mut a: Vec<std::ffi::OsString> = args(words).into_iter().map(Into::into).collect();
            a.extend(chunk.iter().map(|p| os_path(p).into_os_string()));
            let env = [("GIT_INDEX_FILE", index.as_os_str())];
            self.git.run_env(src, a, &env)?;
        }
        Ok(())
    }

    /// Write the files `changed` as `index` has them, once those of tree `now` are aside.
    fn write_home(
        &self,
        aside: &Aside,
        index: &Path,
        now: &str,
        changed: &BTreeSet<Vec<u8>>,
    ) -> Result<()> {
        let src = aside.src;
        let added = self.changed_paths(src, &["--diff-filter=A", "HEAD", now])?;
        for p in changed.intersection(&added) {
            aside.remove_empty(&os_path(p));
        }
        let files = self.changed_paths(src, &["--ignore-submodules=all", "HEAD", now])?;
        let mut back = vec![];
        for p in changed.difference(&added) {
            let path = os_path(p);
            if !files.contains(p) {
                // A submodule's directory. What is in it is not the merge's.
                aside.make_dir(&path)?;
                continue;
            }
            if let Some(way) = obstacle(src, &path)? {
                return Err(TreeError::Invalid(format!(
                    "{} is in the way of a file that a merge of main removed, and the merge is not wholly undone",
                    single_line(&way, MAX_LABEL)
                )));
            }
            back.push(p);
        }
        // The attributes first: Git writes the other files by them.
        let (first, rest): (Vec<_>, Vec<_>) = back
            .into_iter()
            .partition(|p| os_path(p).ends_with(".gitattributes"));
        for paths in [first, rest] {
            // Without `-f` Git leaves a file that came meanwhile, names it and fails.
            self.on_paths(src, index, &["checkout-index", "-u", "--"], &paths)
                .map_err(|e| {
                    // Not the command: its paths would take the room of what Git said.
                    let why = match e {
                        TreeError::Git { stderr, .. } => self.diagnostic(&stderr),
                        e => self.diagnostic(&e.to_string()),
                    };
                    TreeError::Invalid(format!(
                        "a merge of main that the role began is not wholly undone: checkout-index: {why}"
                    ))
                })?;
        }
        Ok(())
    }

    /// The tree that the merge of `base` onto HEAD wrote to the checkout, with the markers of
    /// its conflicts: as Git recorded it, or where it did not get so far, made again.
    fn merged_tree(&self, src: &Path, git_dir: &Path, base: &str) -> Result<String> {
        if merge_heads(git_dir)?.as_deref() == Some(&[base.to_string()]) {
            let auto = ["rev-parse", "--verify", "--quiet", "AUTO_MERGE^{tree}"];
            let auto = self.git.output(src, auto)?;
            let tree = auto.stdout.trim();
            if auto.ok && crate::check_head(tree).is_ok() {
                return Ok(tree.to_owned());
            }
        }
        // `HEAD`, since Git writes that name into the conflicts.
        let out = self.git.output(
            src,
            args(&[
                "-c",
                "merge.conflictStyle=diff3",
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "HEAD",
                base,
            ]),
        )?;
        // 1 is a conflict, with its tree on the first line.
        let tree = out.stdout.lines().next().unwrap_or_default();
        if !matches!(out.code, Some(0 | 1)) || crate::check_head(tree).is_err() {
            return Err(TreeError::Git {
                args: "merge-tree".into(),
                code: out.code,
                stderr: self.diagnostic(&out.stderr),
            });
        }
        Ok(tree.to_owned())
    }

    /// The paths of `git diff` with `between`: the trees, and any options before them.
    fn changed_paths(&self, src: &Path, between: &[&str]) -> Result<BTreeSet<Vec<u8>>> {
        let mut a = args(&[
            "diff",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
        ]);
        a.extend(between.iter().map(|s| s.to_string()));
        a.push("--".into());
        let out = self.git.run_bytes_env(src, a, &[])?;
        Ok(crate::nul_paths(&out).map(<[u8]>::to_vec).collect())
    }

    /// What the checkout has that is in no commit, as `git status` lists it.
    fn uncommitted(&self, src: &Path, behind: &Behind) -> Result<Vec<u8>> {
        let mut status = args(&["status", "--porcelain", "-z", "--untracked-files=all"]);
        let pinned = self.still_pinned(src, behind)?;
        status.extend(self.but_unedited(src, &pinned)?);
        self.git.run_bytes_env(src, status, &[])
    }

    /// The tree of every file in the checkout, by a private index. What took the place of a
    /// submodule of `behind` is in it.
    fn work_tree(&self, src: &Path, git_dir: &Path, behind: &Behind) -> Result<String> {
        self.work_tree_at(src, git_dir, behind, &[])
    }

    /// [`Trees::work_tree`], with the submodules `pins` first put back to HEAD in the private
    /// index: Git stages no conflicted one whose directory is empty.
    fn work_tree_at(
        &self,
        src: &Path,
        git_dir: &Path,
        behind: &Behind,
        pins: &[&[u8]],
    ) -> Result<String> {
        let index = private_index(git_dir, "tree");
        staging_copy(git_dir, &index)?;
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        let mut reset: Vec<std::ffi::OsString> =
            args(&["--literal-pathspecs", "reset", "--quiet", "HEAD", "--"])
                .into_iter()
                .map(Into::into)
                .collect();
        reset.extend(pins.iter().map(|p| os_path(p).into_os_string()));
        let ready = if pins.is_empty() {
            Ok(String::new())
        } else {
            self.git.run_env(src, reset, &env)
        };
        let tree = ready
            .and_then(|_| self.still_behind(src, behind))
            .and_then(|behind| self.stage_all(src, &env, &behind))
            .and_then(|_| self.git.run_env(src, args(&["write-tree"]), &env));
        let _ = std::fs::remove_file(&index);
        Ok(tree?.trim().to_string())
    }

    /// The commit that the merge in the checkout would become with the files as they are now.
    /// No branch has it. None: no merge waits.
    pub(crate) fn waiting_merge(&self, dir: &Path) -> Result<Option<String>> {
        let src = &self.checkout;
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let Some(git_dir) = self.git.checkout_git_dir(src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        let Some(heads) = merge_heads(&git_dir)? else {
            return Ok(None);
        };
        let tree = self.work_tree(src, &git_dir, &read_work(dir)?.behind)?;
        let mut a = args(&[
            "commit-tree",
            &tree,
            "-m",
            "A merge that waits",
            "-p",
            "HEAD",
        ]);
        for theirs in heads {
            a.extend(["-p".to_string(), theirs]);
        }
        let commit = self.git.run(src, a)?.trim().to_string();
        crate::check_head(&commit)?;
        Ok(Some(commit))
    }

    /// The role's merge that waits for its commit: its base and what is left to settle.
    pub(crate) fn merging(&self, dir: &Path) -> Result<Option<(String, Vec<Conflict>)>> {
        let src = &self.checkout;
        let (Some(m), Some(git_dir)) = (read_work(dir)?.merging, self.git.checkout_git_dir(src)?)
        else {
            return Ok(None);
        };
        if merge_heads(&git_dir)?.as_deref() != Some(std::slice::from_ref(&m.base)) {
            return Ok(None);
        }
        Ok(Some((m.base, self.conflicts(src)?)))
    }

    /// The index's unmerged paths, each with the kind of its conflict.
    fn conflicts(&self, src: &Path) -> Result<Vec<Conflict>> {
        let out = self
            .git
            .run_bytes_env(src, args(&["ls-files", "-u", "-z"]), &[])?;
        // `<mode> <object> <stage>\t<path>`: 1 the common base, 2 this branch, 3 main.
        let mut paths = std::collections::BTreeMap::<&[u8], (Vec<u8>, bool)>::new();
        for entry in crate::nul_paths(&out) {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let (meta, path) = (&entry[..tab], &entry[tab + 1..]);
            let of = paths.entry(path).or_default();
            of.0.extend(meta.last());
            of.1 |= meta.starts_with(b"160000 ");
        }
        let names: Vec<&[u8]> = paths.keys().copied().collect();
        let sizes = self.marker_sizes(src, &names, &[])?;
        let heads = match self.git.checkout_git_dir(src)? {
            Some(git_dir) => merge_heads(&git_dir)?.unwrap_or_default(),
            None => vec![],
        };
        let labels = self.labels(src, "HEAD", &heads, None)?;
        Ok(paths
            .into_iter()
            .map(|(path, (stages, pin))| {
                let size = sizes.get(path).copied().unwrap_or(7);
                let file = src.join(os_path(path));
                let marked = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
                    && std::fs::read(&file).is_ok_and(|text| {
                        String::from_utf8_lossy(&text)
                            .lines()
                            .any(|l| is_marker(l, size) || labels.mark(l))
                    });
                let kind = match stages.as_slice() {
                    b"123" => "both sides changed it",
                    b"23" => "both sides added it",
                    b"12" => "changed on this branch, deleted or renamed on main",
                    b"13" => "deleted or renamed on this branch, changed on main",
                    b"2" => "this branch has it, by a rename or a new directory",
                    b"3" => "main has it, by a rename or a new directory",
                    _ => "both sides deleted or renamed it",
                };
                Conflict {
                    path: whole(path),
                    kind,
                    marked,
                    pin,
                }
            })
            .collect())
    }

    /// Origin's branch head, fetched into its tracking ref; `None` when origin has no such
    /// branch. Exact name only. Without the clone lock, which a turn's sandbox cannot
    /// write: the fetch names one ref, and git locks it.
    pub(crate) async fn origin_head(
        &self,
        _file: &TaskFile,
        branch: &str,
    ) -> Result<Option<String>> {
        let clone = self.checkout.clone();
        let heads = format!("refs/heads/{branch}");
        let listed = self
            .git
            .remote(&clone, args(&["ls-remote", "origin", &heads]))
            .await?;
        let found = listed
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == heads)
            .map(|(sha, _)| sha.trim().to_string());
        let Some(sha) = found else {
            return Ok(None);
        };
        crate::check_head(&sha)
            .map_err(|_| TreeError::Invalid("origin listed an invalid head".into()))?;
        let tracking = format!("+{heads}:refs/remotes/origin/{branch}");
        self.git
            .remote(&clone, args(&["fetch", "--quiet", "origin", &tracking]))
            .await?;
        Ok(Some(sha))
    }

    /// Push `head` unless origin has it. Fast-forward only. `Ok(true)`: pushed now.
    async fn push_owed(
        &self,
        dir: &Path,
        src: &Path,
        file: &TaskFile,
        branch: &str,
        head: &str,
        rec: &mut WorkRecord,
    ) -> Result<std::result::Result<bool, Refused>> {
        let is_ancestor = |a: &str, b: &str| self.holds(src, b, a);
        let remote = self.origin_head(file, branch).await?;
        if let Some(r) = &remote {
            if self.holds(src, r, head)? {
                // Origin has it: pushed by an earlier step or by the agent itself.
                rec.pushed = Some(r.clone());
                rec.pending = None;
                write_work(dir, rec)?;
                return Ok(Ok(false));
            }
            if !is_ancestor(r, head)? {
                let ours =
                    rec.pushed.as_deref() == Some(r.as_str()) || is_ancestor(r, &file.start)?;
                return Ok(Err(if ours {
                    Refused::Blocked(format!(
                        "history rewritten: HEAD {head} does not contain {r}, which origin's branch has"
                    ))
                } else {
                    Refused::Push {
                        local: head.to_string(),
                        remote: Some(r.clone()),
                        why: "origin's branch has commits this one lacks".into(),
                    }
                }));
            }
        }
        // Owed: written before the remote was read, unless origin was thought to hold HEAD
        // (it lost it since). HEAD holds any earlier debt (checked before staging).
        if rec.pending.as_deref() != Some(head) {
            rec.pending = Some(head.to_string());
            write_work(dir, rec)?;
        }
        let mut a = args(&["push", "--porcelain", "--no-verify", "origin"]);
        a.push(format!("{head}:refs/heads/{branch}"));
        // A push ended before its answer may have landed: it stays owed, and the next try
        // asks origin first.
        let out = self.git.remote_output(src, &a).await?;
        if out.ok {
            rec.pushed = Some(head.to_string());
            rec.pending = None;
            write_work(dir, rec)?;
            return Ok(Ok(true));
        }
        let now = self.origin_head(file, branch).await.ok().flatten();
        if now.as_deref() == Some(head) {
            rec.pushed = Some(head.to_string());
            rec.pending = None;
            write_work(dir, rec)?;
            return Ok(Ok(true));
        }
        let why = out
            .stdout
            .lines()
            .find(|l| l.starts_with('!'))
            .or_else(|| out.stderr.lines().find(|l| !l.trim().is_empty()))
            .unwrap_or("no message");
        Ok(Err(Refused::Push {
            local: head.to_string(),
            remote: now,
            why: self.diagnostic(why),
        }))
    }

    /// Reclaim a dead step's locks in the tree's checkout, under `work.lock` (the turn start
    /// runs it before it refreshes the branch).
    pub fn reclaim_step_locks(&self, dir: &Path) -> Result<()> {
        if !dir.join(WORK_LOCK).exists() {
            return Ok(());
        }
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        if let Some(git_dir) = self.git.checkout_git_dir(&self.checkout)? {
            reclaim_marked(&git_dir);
        }
        Ok(())
    }

    /// `hgl-ai work status`.
    pub async fn work_status(&self, dir: &Path, file: &TaskFile) -> Result<Status> {
        let (Some(branch), false) = (file.branch.as_deref(), file.review) else {
            return Err(TreeError::Invalid("not an implementor tree".into()));
        };
        let local = file.local().unwrap_or(branch).to_string();
        let src = self.checkout.clone();
        let Some(git_dir) = self.git.checkout_git_dir(&src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        let on = self.git.output(&src, ["symbolic-ref", "--quiet", "HEAD"])?;
        let on = on
            .stdout
            .trim()
            .strip_prefix("refs/heads/")
            .map(|b| single_line(b, MAX_LABEL));
        let head = self.rev(&src, "HEAD")?;
        let pushed = self
            .origin_head(file, branch)
            .await
            .map_err(|e| self.diagnostic(&e.to_string()));
        let record = read_work(dir)?;
        let status = self.changed(&src, &record.behind)?;
        let mut changed = Named::default();
        for e in crate::nul_paths(&status).filter(|p| !p.is_empty()) {
            changed.push(&String::from_utf8_lossy(e));
        }
        Ok(Status {
            branch: single_line(branch, MAX_LABEL),
            local: single_line(&local, MAX_LABEL),
            on,
            head,
            pushed,
            operation: operation(&git_dir),
            changed,
            record,
        })
    }
}

/// What a step's lock files hold; git's own `index.lock` holds index bytes (`DIRC`) and its
/// `HEAD.lock` a ref or an object name.
const LOCK_MARK: &[u8] = b"hgl-ai work step lock\n";

/// One of git's lock files (`index.lock`, `HEAD.lock`) taken by the step. It is published
/// whole, already carrying [`LOCK_MARK`]: written to a private file, then hard-linked to
/// the lock's path, which fails when the path exists (as git's `O_EXCL` create fails).
/// A lock carrying the mark is a dead step's (steps run one at a time under `work.lock`,
/// which the caller holds) and is removed; any other is left. Removed on drop.
struct MarkedLock {
    path: PathBuf,
}

impl MarkedLock {
    /// `None` when anyone else holds it.
    fn take(git_dir: &Path, name: &str) -> Result<Option<MarkedLock>> {
        let path = git_dir.join(name);
        if is_marked(&path) {
            let _ = std::fs::remove_file(&path);
        }
        let tmp = private_index(git_dir, "lock");
        write_new(&tmp, LOCK_MARK)?;
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(Some(MarkedLock { path })),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(TreeError::io(&path, e)),
        }
    }
}

impl Drop for MarkedLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Why the step defers: a git process whose working directory is in the checkout `src`
/// (not this process). `None` when there is none. A listing that cannot be read is an
/// error: the step defers then too.
fn git_running(src: &Path, rules: &Rules) -> Result<Option<Refused>> {
    // Linux: only in the bridge's PID namespace is every process of the checkout visible;
    // a command sandboxed in a namespace of its own (Codex runs each in one) cannot see a
    // sibling's git. The decision is then the bridge's, at turn end.
    if cfg!(target_os = "linux") {
        let own = own_pid_ns();
        if own.is_none() || rules.pid_ns != own {
            return Ok(Some(Refused::Blocked(
                "this command cannot see every process of the checkout (its PID namespace is not the bridge's); deferred to the bridge's step at turn end".into(),
            )));
        }
    }
    let pids = git_processes_in(src)?;
    Ok(pids
        .first()
        .map(|pid| Refused::Busy(format!("a git (pid {pid}) is running in the checkout"))))
}

/// This process's PID namespace (`pid:[<inode>]`), on Linux.
pub fn own_pid_ns() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link("/proc/self/ns/pid")
            .ok()
            .map(|p| p.display().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The pids of `git*` processes whose working directory is inside `src`.
fn git_processes_in(src: &Path) -> Result<Vec<u32>> {
    let root = src.canonicalize().map_err(|e| TreeError::io(src, e))?;
    let me = std::process::id();
    let mut found = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let procs = std::fs::read_dir("/proc").map_err(|e| TreeError::io(Path::new("/proc"), e))?;
        for p in procs.flatten() {
            let Some(pid) = p.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            let is_git = std::fs::read_to_string(p.path().join("comm"))
                .is_ok_and(|c| c.trim_end().starts_with("git"));
            if is_git
                && std::fs::read_link(p.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(&root))
            {
                found.push(pid);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let run = |program: &str| {
            std::process::Command::new(program)
                .args(["-a", "-c", "git", "-d", "cwd", "-F", "pn"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
        };
        let out = run("/usr/sbin/lsof")
            .or_else(|_| run("lsof"))
            .map_err(|e| TreeError::Invalid(format!("listing git processes: {e}")))?;
        // lsof exits 1 when nothing matches.
        if !out.status.success() && !(out.status.code() == Some(1) && out.stdout.is_empty()) {
            return Err(TreeError::Invalid(format!(
                "listing git processes failed ({:?})",
                out.status.code()
            )));
        }
        let mut pid = None;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(p) = line.strip_prefix('p') {
                pid = p.parse::<u32>().ok();
            } else if let (Some(path), Some(p)) = (line.strip_prefix('n'), pid)
                && p != me
                && Path::new(path).starts_with(&root)
            {
                found.push(p);
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// Remove the checkout's `index.lock` and `HEAD.lock` when a dead step left them (they
/// carry the mark). The caller holds `work.lock`. Git's own are left.
fn reclaim_marked(git_dir: &Path) {
    for name in ["index.lock", "HEAD.lock"] {
        let p = git_dir.join(name);
        if is_marked(&p) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Whether the file at `p` is a lock a step published.
fn is_marked(p: &Path) -> bool {
    use std::io::Read as _;
    let mut head = [0u8; LOCK_MARK.len()];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head == *LOCK_MARK
}

/// The checkout's `index.lock` and `HEAD.lock`, held by the step.
struct CheckoutLocks {
    git_dir: PathBuf,
    _index: MarkedLock,
    head: Option<MarkedLock>,
}

impl CheckoutLocks {
    /// `index.lock`, or `None` when anyone else holds it. `HEAD.lock` comes later
    /// ([`CheckoutLocks::hold_head`]).
    fn take(git_dir: &Path) -> Result<Option<CheckoutLocks>> {
        let Some(index) = MarkedLock::take(git_dir, "index.lock")? else {
            return Ok(None);
        };
        Ok(Some(CheckoutLocks {
            git_dir: git_dir.to_path_buf(),
            _index: index,
            head: None,
        }))
    }

    /// Hold `HEAD.lock` (already held: nothing to do); `false` when anyone else holds it.
    fn hold_head(&mut self) -> Result<bool> {
        if self.head.is_some() {
            return Ok(true);
        }
        self.retake_head()
    }

    /// Whether HEAD names the task branch, read from the file while `HEAD.lock` is ours.
    fn on_branch(&self, local: &str) -> Result<bool> {
        if self.head.is_none() {
            return Ok(false);
        }
        let p = self.git_dir.join("HEAD");
        let text = crate::read_regular(&p).map_err(|e| TreeError::io(&p, e))?;
        Ok(text.trim_end() == format!("ref: refs/heads/{local}"))
    }

    /// Hold `HEAD.lock` with HEAD on the task branch, or keep the journal for a later step.
    fn keep_head(&mut self, local: &str) -> Result<()> {
        if !self.hold_head()? {
            let why = "HEAD is locked by a running git; the journal is kept";
            return Err(TreeError::Busy(why.into()));
        }
        if !self.on_branch(local)? {
            let why = "HEAD is off the task branch; the journal is kept";
            return Err(TreeError::Invalid(why.into()));
        }
        Ok(())
    }

    fn release_head(&mut self) {
        self.head = None;
    }

    /// Take `HEAD.lock` again; `false` when anyone else holds it.
    fn retake_head(&mut self) -> Result<bool> {
        self.head = MarkedLock::take(&self.git_dir, "HEAD.lock")?;
        Ok(self.head.is_some())
    }

    /// `new` becomes the index, by one rename, while the step's `index.lock` keeps every
    /// other writer out.
    fn install(&self, new: &Path) -> Result<()> {
        let index = self.git_dir.join("index");
        std::fs::rename(new, &index).map_err(|e| TreeError::io(&index, e))
    }
}

/// A private index file of this step, named afresh.
fn private_index(git_dir: &Path, tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    git_dir.join(format!(
        "{PRIVATE_PREFIX}{tag}.{}.{n}.index",
        std::process::id()
    ))
}

/// Remove private index files (and their locks) left by stopped steps: only steps use
/// them, under the work lock the caller holds, and each step names its own afresh.
fn clear_private_indexes(git_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(git_dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PRIVATE_PREFIX)
            && (name.ends_with(".index")
                || name.ends_with(".index.lock")
                || name.ends_with(".rustfmt"))
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(e.path());
        } else if name.starts_with(PRIVATE_PREFIX)
            && name.ends_with(".dir")
            && e.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// `to`, a private index, as a copy of the tree's index. The copy keeps the index's
/// timestamp: git content-checks entries whose recorded time is at least the index file's
/// (a change made within the timestamp's granularity that leaves the size unchanged is
/// caught by that check), and a copy stamped "now" drops every entry from the check,
/// losing such a change from the staging (hgl-ai#907).
fn staging_copy(git_dir: &Path, to: &Path) -> Result<()> {
    let index = git_dir.join("index");
    let _ = std::fs::remove_file(to);
    if !index.is_file() {
        return Ok(());
    }
    std::fs::copy(&index, to).map_err(|e| TreeError::io(to, e))?;
    let modified = std::fs::metadata(&index)
        .ok()
        .and_then(|m| m.modified().ok());
    if let Some(modified) = modified
        && let Ok(file) = std::fs::OpenOptions::new().write(true).open(to)
    {
        let _ = file.set_times(std::fs::FileTimes::new().set_modified(modified));
    }
    Ok(())
}

/// Private directories inside `git_dir` for rendering Git-generated expected and labeled
/// copies. User files are never moved here (they use `<dir>/undo` with `Merging.restoring`).
struct LabelStage {
    root: PathBuf,
    expected: PathBuf,
    labeled: PathBuf,
}

impl LabelStage {
    fn new(git_dir: &Path) -> Result<Self> {
        use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{PRIVATE_PREFIX}label.{}.{n}.dir", std::process::id());
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let git_fd = open(git_dir, dir_flags, Mode::empty())
            .map_err(|e| TreeError::io(git_dir, std::io::Error::from(e)))?;
        let root = git_dir.join(&name);
        mkdirat(&git_fd, name.as_str(), Mode::RWXU)
            .map_err(|e| TreeError::io(&root, std::io::Error::from(e)))?;
        let stage = LabelStage {
            expected: root.join("expected"),
            labeled: root.join("labeled"),
            root,
        };
        let root_fd = openat(&git_fd, name.as_str(), dir_flags, Mode::empty())
            .map_err(|e| TreeError::io(&stage.root, std::io::Error::from(e)))?;
        for (sub, path) in [("expected", &stage.expected), ("labeled", &stage.labeled)] {
            mkdirat(&root_fd, sub, Mode::RWXU)
                .map_err(|e| TreeError::io(path, std::io::Error::from(e)))?;
        }
        Ok(stage)
    }
}

impl Drop for LabelStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Open the parent directory of relative `path` under `root` without following any symlink,
/// returning `(parent_dir_fd, file_name)`. Returns `Ok(None)` if a component is missing,
/// not a directory, or a symlink.
fn open_parent(
    root: &std::os::fd::OwnedFd,
    root_path: &Path,
    path: &[u8],
) -> Result<Option<(std::os::fd::OwnedFd, std::ffi::OsString)>> {
    use rustix::{
        fs::{Mode, OFlags, openat},
        io::Errno,
    };
    let rel = os_path(path);
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(name) => parts.push(name),
            _ => return Ok(None),
        }
    }
    let Some((file_name, dirs)) = parts.split_last() else {
        return Ok(None);
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut cur = root.try_clone().map_err(|e| TreeError::io(root_path, e))?;
    let mut at = root_path.to_path_buf();
    for dir in dirs {
        at.push(dir);
        match openat(&cur, *dir, flags, Mode::empty()) {
            Ok(next) => cur = next,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
            Err(e) => return Err(TreeError::io(&at, std::io::Error::from(e))),
        }
    }
    Ok(Some((cur, file_name.to_os_string())))
}

fn same_inode(a: &rustix::fs::Stat, b: &rustix::fs::Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

/// Whether `path`'s parent directory under `src_fd` still resolves to `expected_parent`.
fn parent_still_bound(
    src_fd: &std::os::fd::OwnedFd,
    src: &Path,
    path: &[u8],
    expected_parent: &rustix::fs::Stat,
) -> Result<bool> {
    use rustix::fs::fstat;
    let Some((fresh, _)) = open_parent(src_fd, src, path)? else {
        return Ok(false);
    };
    let fresh_st = fstat(&fresh).map_err(|e| TreeError::io(src, std::io::Error::from(e)))?;
    Ok(same_inode(expected_parent, &fresh_st))
}

/// Fill `buf` until it is full or EOF is reached.
fn read_chunk(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read as _;
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// The executable mode bits produced by creating a `0o777` file under the current `umask`.
fn default_exec_mode(git_dir: &Path) -> Result<rustix::fs::RawMode> {
    use rustix::fs::{Mode, OFlags, fstat, open};
    let probe = private_index(git_dir, "mode");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
    let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = open(&probe, flags, Mode::from_raw_mode(0o777))
        .map_err(|e| TreeError::io(&probe, e.into()))?;
    let st = fstat(&fd).map_err(|e| TreeError::io(&probe, e.into()));
    drop(fd);
    let _ = std::fs::remove_file(&probe);
    Ok(st?.st_mode)
}

/// Stream-hash an open regular file in the same `Prints` format as [`Aside`].
fn stream_print(file: &mut std::fs::File, st: &rustix::fs::Stat, path: &Path) -> Result<String> {
    use std::io::Seek as _;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| TreeError::io(path, e))?;
    aside::stream_print_reader(file, st.st_mode).map_err(|e| TreeError::io(path, e))
}

/// Compare two open regular files in fixed chunks, including executable mode bits.
#[allow(clippy::too_many_arguments)]
fn files_equal(
    expected: &mut std::fs::File,
    expected_st: &rustix::fs::Stat,
    actual: &mut std::fs::File,
    actual_st: &rustix::fs::Stat,
    expected_path: &Path,
    actual_path: &Path,
) -> Result<bool> {
    use rustix::fs::FileType;
    use std::io::Seek as _;
    if FileType::from_raw_mode(actual_st.st_mode) != FileType::RegularFile
        || actual_st.st_size != expected_st.st_size
        || (actual_st.st_mode & 0o111) != (expected_st.st_mode & 0o111)
    {
        return Ok(false);
    }
    expected
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|e| TreeError::io(expected_path, e))?;
    let mut buf_a = [0u8; 8192];
    let mut buf_b = [0u8; 8192];
    let io_a = |e| TreeError::io(expected_path, e);
    let io_b = |e| TreeError::io(actual_path, e);
    loop {
        let n_a = read_chunk(expected, &mut buf_a).map_err(io_a)?;
        let n_b = read_chunk(actual, &mut buf_b).map_err(io_b)?;
        if n_a != n_b || buf_a[..n_a] != buf_b[..n_b] {
            return Ok(false);
        }
        if n_a == 0 {
            return Ok(true);
        }
    }
}

/// Whether `name` in `dir` is a regular file whose executable bits and bytes equal
/// `expected` (never follows symlinks, never blocks on a FIFO, uses fixed chunk memory).
#[allow(clippy::too_many_arguments)]
fn regular_matches_expected(
    dir: &std::os::fd::OwnedFd,
    name: &OsStr,
    path: &Path,
    expected: &mut std::fs::File,
    expected_st: &rustix::fs::Stat,
    expected_path: &Path,
) -> Result<bool> {
    use rustix::{
        fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat},
        io::Errno,
    };
    let st = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(false),
        Err(e) => return Err(TreeError::io(path, std::io::Error::from(e))),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
        || st.st_size != expected_st.st_size
        || (st.st_mode & 0o111) != (expected_st.st_mode & 0o111)
    {
        return Ok(false);
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(false);
        }
        Err(e) => return Err(TreeError::io(path, std::io::Error::from(e))),
    };
    let io = |e: Errno| TreeError::io(path, e.into());
    let actual_st = fstat(&fd).map_err(io)?;
    let mut actual = std::fs::File::from(fd);
    files_equal(
        expected,
        expected_st,
        &mut actual,
        &actual_st,
        expected_path,
        path,
    )
}

fn open_staged_regular(
    root: &std::os::fd::OwnedFd,
    root_path: &Path,
    path: &[u8],
) -> Result<(std::fs::File, rustix::fs::Stat)> {
    let full = root_path.join(os_path(path));
    let Some((parent, name)) = open_parent(root, root_path, path)? else {
        return Err(TreeError::Invalid(format!(
            "staged file missing: {}",
            whole(path)
        )));
    };
    open_regular_at(&parent, &name)
        .map_err(|e| TreeError::io(&full, e.into()))?
        .ok_or_else(|| {
            TreeError::Invalid(format!(
                "staged path is not a regular file: {}",
                whole(path)
            ))
        })
}

fn open_regular_at(
    parent: &std::os::fd::OwnedFd,
    name: &OsStr,
) -> rustix::io::Result<Option<(std::fs::File, rustix::fs::Stat)>> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat(parent, name, flags, Mode::empty())?;
    let st = fstat(&fd)?;
    Ok(
        (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile)
            .then(|| (std::fs::File::from(fd), st)),
    )
}

fn record_dirty(dir: &Path, rec: &mut WorkRecord, path: &[u8]) -> Result<()> {
    if let Some(m) = &mut rec.merging {
        m.dirty.insert(path_key(path));
    }
    write_work(dir, rec)
}

fn clear_restoring(
    dir: &Path,
    dir_fd: &std::os::fd::OwnedFd,
    rec: &mut WorkRecord,
    path: &[u8],
) -> Result<()> {
    use rustix::fs::{AtFlags, unlinkat};
    if let Some(m) = &mut rec.merging
        && let Some(prints) = &mut m.restoring
    {
        prints.remove(&path_key(path));
        if prints.is_empty() {
            m.restoring = None;
            let _ = unlinkat(dir_fd, aside::HELD, AtFlags::REMOVEDIR);
        }
    }
    write_work(dir, rec)
}

fn validate_archived(archived: &BTreeMap<String, Archived>) -> Result<()> {
    for name in archived.keys() {
        // Older formatters derived the archive name from their fixed holding slot.
        // Keep those journal keys readable so recovery can check the original inode in place.
        if aside::archive_base_hash(name).is_none()
            && aside::archive_base(name) != Some(format::ORIGINAL)
        {
            return Err(TreeError::Invalid(format!(
                "invalid archived filename in work record: {}",
                single_line(name, MAX_LABEL)
            )));
        }
    }
    Ok(())
}

fn set_archived_entry(
    dir: &Path,
    rec: &mut WorkRecord,
    name: &str,
    entry: Option<Archived>,
) -> Result<()> {
    match entry {
        Some(entry) => {
            rec.archived.insert(name.to_owned(), entry);
        }
        None => {
            rec.archived.remove(name);
        }
    }
    write_work(dir, rec)
}

fn give_back_recorded(
    aside: &Aside<'_>,
    dir: &Path,
    rec: &mut WorkRecord,
    paths: &BTreeSet<Vec<u8>>,
    mismatched: &mut BTreeSet<Vec<u8>>,
) -> Result<()> {
    let taken: BTreeSet<String> = rec.archived.keys().cloned().collect();
    let is_taken = |name: &str| taken.contains(name);
    let mut on_record =
        |name: &str, entry: Option<Archived>| set_archived_entry(dir, rec, name, entry);
    aside.give_back_with(paths, mismatched, &is_taken, &mut on_record)
}

/// Older work records held archived originals in undo. Move those names to scratch
/// without replacing an existing archive or changing the inode behind an open descriptor.
fn open_archives(dir: &Path, rec: &WorkRecord) -> Result<rustix::fd::OwnedFd> {
    use rustix::{
        fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, open, renameat_with, statat},
        io::Errno,
    };
    validate_archived(&rec.archived)?;
    let archive_dir = dir.join(aside::ARCHIVES);
    let archive_fd = aside::open_archive_dir(&archive_dir)?;
    let undo = dir.join(aside::HELD);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let held_fd = match open(&undo, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(archive_fd),
        Err(e) => return Err(TreeError::io(&undo, e.into())),
    };
    for name in rec.archived.keys() {
        let path = undo.join(name);
        match statat(&held_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {}
            Ok(_) => {
                return Err(TreeError::Invalid(format!(
                    "archived original is not a regular file: {}",
                    path.display()
                )));
            }
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(TreeError::io(&path, e.into())),
        }
        renameat_with(&held_fd, name, &archive_fd, name, RenameFlags::NOREPLACE)
            .map_err(|e| TreeError::io(&path, e.into()))?;
    }
    Ok(archive_fd)
}

/// Reconcile any interrupted `linkat` + `unlinkat` archive pair where both `<hash>` and
/// its archive name still refer to the same inode (`st_nlink == 2`),
/// removing the duplicate `<hash>` link so recovery can finish cleanly (hgl-ai#5681).
fn reconcile_archived_links(dir: &Path, rec: &WorkRecord) -> Result<()> {
    use rustix::{
        fs::{AtFlags, Mode, OFlags, fstat, open, openat, statat},
        io::Errno,
    };
    if rec.archived.is_empty() {
        return Ok(());
    }
    let archive_fd = open_archives(dir, rec)?;
    let undo = dir.join(aside::HELD);
    let dflags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let held_fd = match open(&undo, dflags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(TreeError::io(&undo, e.into())),
    };
    let rflags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    for name in rec.archived.keys() {
        let Some(hash) = aside::archive_base_hash(name) else {
            continue;
        };
        let arch_path = dir.join(aside::ARCHIVES).join(name);
        let arch_st = match statat(&archive_fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(TreeError::io(&arch_path, e.into())),
        };
        let held_path = undo.join(hash);
        let fd = match openat(&held_fd, hash, rflags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
                continue;
            }
            Err(e) => return Err(TreeError::io(&held_path, e.into())),
        };
        let file = std::fs::File::from(fd);
        let held_st = fstat(&file).map_err(|e| TreeError::io(&held_path, e.into()))?;
        if held_st.st_dev == arch_st.st_dev
            && held_st.st_ino == arch_st.st_ino
            && held_st.st_nlink == 2
        {
            let p = &held_path;
            let _ = aside::unlink_if_same_inode(&held_fd, hash, p, &file, &held_st, true)?;
        }
    }
    Ok(())
}

/// Fail if any archived original recorded in `WorkRecord.archived` has an invalid name or was
/// modified on disk.
fn check_archived(dir: &Path, rec: &WorkRecord) -> Result<()> {
    if rec.archived.is_empty() {
        return Ok(());
    }
    let archive_fd = open_archives(dir, rec)?;
    let archive_dir = dir.join(aside::ARCHIVES);
    let mut changed = Vec::new();
    for (name, entry) in &rec.archived {
        let path = archive_dir.join(name);
        if let Some(found) = aside::print_of_entry(&archive_fd, name, &path)?
            && found != entry.print
        {
            changed.push(format!("{} is in {}", entry.path, path.display()));
        }
    }
    if !changed.is_empty() {
        return Err(TreeError::Invalid(format!(
            "somebody modified archived originals of conflicted files: {}",
            changed.join(", ")
        )));
    }
    Ok(())
}

/// Forget untouched archives once their merge is over. Without writer exclusion the original
/// stays in scratch until task tree removal, so a late writer does not lose its file. Keep
/// changed originals and their journal entries, reporting each one.
fn cleanup_archived(dir: &Path, rec: &mut WorkRecord) -> Result<()> {
    if rec.archived.is_empty() {
        return Ok(());
    }
    let archive_fd = open_archives(dir, rec)?;
    let archive_dir = dir.join(aside::ARCHIVES);
    let entries = rec.archived.clone();
    let mut kept = Vec::new();
    for (name, entry) in entries {
        let path = archive_dir.join(&name);
        match aside::cleanup_archive(&archive_fd, &name, &path, &entry.print)? {
            aside::ArchiveCleanup::Removed => {
                rec.archived.remove(&name);
            }
            aside::ArchiveCleanup::Retained => {
                tracing::warn!(
                    path = %path.display(),
                    "retaining archived original without writer exclusion"
                );
                rec.archived.remove(&name);
            }
            aside::ArchiveCleanup::Changed => {
                kept.push(format!("{} is in {}", entry.path, path.display()));
            }
        }
    }
    let _ = std::fs::remove_dir(dir.join(aside::HELD));
    if !kept.is_empty() {
        let _ = write_work(dir, rec);
        return Err(TreeError::Invalid(format!(
            "somebody modified archived originals of conflicted files: {}",
            kept.join(", ")
        )));
    }
    Ok(())
}

enum Discard {
    /// Held file was untouched and has been removed (with Linux read lease) or archived into
    /// `<dir>/tmp/orig.<name>*` under `WorkRecord.archived` (without leases).
    Removed,
    /// Held file was modified, replaced, or held open by a writer and stays named at this path.
    Kept(PathBuf),
}

/// Remove `held_name` from `held_fd` only when it is still an untouched regular file matching
/// `expected`. On Linux, an `F_RDLCK` lease on the `O_RDONLY` descriptor guarantees no process
/// holds the inode open for writing before unlinking, and `unlink_if_same_inode` binds removal
/// to the verified inode. On platforms without leases, the original inode is never unlinked
/// to 0 links: it is archived into `<dir>/tmp/orig.<name>*` under `WorkRecord.archived` so late
/// open-fd writes are detected on recovery.
#[allow(clippy::too_many_arguments)]
fn discard_if_untouched(
    dir: &Path,
    rec: &mut WorkRecord,
    held_fd: &std::os::fd::OwnedFd,
    held_name: &str,
    held_path: &Path,
    expected: &mut std::fs::File,
    expected_st: &rustix::fs::Stat,
    expected_path: &Path,
    expected_print: &str,
    path: &[u8],
    exact_mode: bool,
) -> Result<Discard> {
    use rustix::{
        fs::{FileType, Mode, OFlags, fstat, openat},
        io::Errno,
    };
    use std::io::Seek as _;
    let io_held = |e: Errno| TreeError::io(held_path, e.into());
    let io_err = |e| TreeError::io(held_path, e);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(held_fd, held_name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Discard::Removed),
        Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(Discard::Kept(held_path.to_path_buf()));
        }
        Err(e) => return Err(io_held(e)),
    };
    let mut held_file = std::fs::File::from(fd);

    #[cfg(target_os = "linux")]
    match aside::try_exclusive_lease(&held_file, held_path)? {
        aside::ExclusiveLease::Busy => return Ok(Discard::Kept(held_path.to_path_buf())),
        aside::ExclusiveLease::Acquired(guard) => {
            let pre_st = fstat(&held_file).map_err(io_held)?;
            if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
                || pre_st.st_nlink != 1
                || (exact_mode && pre_st.st_mode != expected_st.st_mode)
            {
                return Ok(Discard::Kept(held_path.to_path_buf()));
            }
            if !files_equal(
                expected,
                expected_st,
                &mut held_file,
                &pre_st,
                expected_path,
                held_path,
            )? {
                return Ok(Discard::Kept(held_path.to_path_buf()));
            }
            let post_st = fstat(&held_file).map_err(io_held)?;
            if !aside::same_stat(&pre_st, &post_st) || !guard.still_exclusive() {
                return Ok(Discard::Kept(held_path.to_path_buf()));
            }
            #[cfg(test)]
            swap_point(SwapPoint::BeforeUnlink(path));
            if !aside::unlink_if_same_inode(
                held_fd, held_name, held_path, &held_file, &pre_st, false,
            )? {
                return Ok(Discard::Kept(held_path.to_path_buf()));
            }
            return Ok(Discard::Removed);
        }
        aside::ExclusiveLease::Unsupported => {}
    }

    let pre_st = fstat(&held_file).map_err(io_held)?;
    if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
        || pre_st.st_nlink != 1
        || (exact_mode && pre_st.st_mode != expected_st.st_mode)
    {
        return Ok(Discard::Kept(held_path.to_path_buf()));
    }
    if !files_equal(
        expected,
        expected_st,
        &mut held_file,
        &pre_st,
        expected_path,
        held_path,
    )? {
        return Ok(Discard::Kept(held_path.to_path_buf()));
    }
    let mid_st = fstat(&held_file).map_err(io_held)?;
    if !aside::same_stat(&pre_st, &mid_st) {
        return Ok(Discard::Kept(held_path.to_path_buf()));
    }
    #[cfg(test)]
    swap_point(SwapPoint::BeforeUnlink(path));
    let taken: BTreeSet<String> = rec.archived.keys().cloned().collect();
    let is_taken = |name: &str| taken.contains(name);
    let mut on_record =
        |name: &str, entry: Option<Archived>| set_archived_entry(dir, rec, name, entry);
    let Some(archive_path) = aside::archive_original(
        held_fd,
        held_name,
        held_path,
        &dir.join(aside::ARCHIVES),
        &held_file,
        &pre_st,
        path,
        expected_print,
        &is_taken,
        &mut on_record,
    )?
    else {
        return Ok(Discard::Kept(held_path.to_path_buf()));
    };
    let post_st = fstat(&held_file).map_err(io_held)?;
    let start = std::io::SeekFrom::Start(0);
    held_file.seek(start).map_err(io_err)?;
    let eq = files_equal(
        expected,
        expected_st,
        &mut held_file,
        &post_st,
        expected_path,
        held_path,
    )?;
    let end_st = fstat(&held_file).map_err(io_held)?;
    if eq && aside::same_stat(&post_st, &end_st) {
        return Ok(Discard::Removed);
    }
    Ok(Discard::Kept(archive_path))
}

/// Put `held_name` back into `src_parent/name` without overwriting anything new. If the slot
/// is taken and `held_name` still matches `expected`, discard it; otherwise keep it durably
/// in `<dir>/undo` and report its path.
#[allow(clippy::too_many_arguments)]
fn restore_held(
    dir: &Path,
    dir_fd: &std::os::fd::OwnedFd,
    rec: &mut WorkRecord,
    held_fd: &std::os::fd::OwnedFd,
    held_name: &str,
    src_parent: &std::os::fd::OwnedFd,
    name: &OsStr,
    path: &[u8],
    expected: &mut std::fs::File,
    expected_st: &rustix::fs::Stat,
    expected_path: &Path,
    expected_print: &str,
) -> Result<Labeled> {
    use rustix::{
        fs::{RenameFlags, renameat_with},
        io::Errno,
    };
    let held_path = dir.join(aside::HELD).join(held_name);
    match renameat_with(held_fd, held_name, src_parent, name, RenameFlags::NOREPLACE) {
        Ok(()) => {
            clear_restoring(dir, dir_fd, rec, path)?;
            Ok(Labeled::Changed(whole(path)))
        }
        Err(Errno::EXIST) => match discard_if_untouched(
            dir,
            rec,
            held_fd,
            held_name,
            &held_path,
            expected,
            expected_st,
            expected_path,
            expected_print,
            path,
            false,
        )? {
            Discard::Removed => {
                clear_restoring(dir, dir_fd, rec, path)?;
                Ok(Labeled::Changed(whole(path)))
            }
            Discard::Kept(kept_at) => Err(TreeError::Invalid(format!(
                "the conflicted file {} changed while labeling conflict separators, and its moved copy is kept at {}",
                whole(path),
                kept_at.display()
            ))),
        },
        Err(e) => Err(TreeError::Invalid(format!(
            "the conflicted file {} changed while labeling conflict separators, and its moved copy could not be restored ({}): kept at {}",
            whole(path),
            std::io::Error::from(e),
            held_path.display()
        ))),
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapPoint<'a> {
    BeforeMove(&'a [u8]),
    AfterMove(&'a [u8]),
    BeforePlace(&'a [u8]),
    AfterPlace(&'a [u8]),
    BeforeUnlink(&'a [u8]),
}

#[cfg(test)]
type SwapHook = Option<Box<dyn FnMut(SwapPoint<'_>)>>;

#[cfg(test)]
thread_local! {
    static ON_SWAP: std::cell::RefCell<SwapHook> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn swap_point(point: SwapPoint<'_>) {
    ON_SWAP.with(|hook| {
        if let Some(f) = hook.borrow_mut().as_mut() {
            f(point);
        }
    });
}

/// Replace each path in `src` with its rendered labeled file in `stage.labeled` one file at
/// a time, using fixed chunk memory and O(1) file descriptors. Worktree copies are moved into
/// `<dir>/undo` under `Merging.restoring` before swapping so crashes recover cleanly, and
/// concurrent edits (bytes, executable bits, type changes, or moved parent directories) are
/// never overwritten or deleted (hgl-ai#5681).
fn replace_labeled_files(
    src: &Path,
    dir: &Path,
    rec: &mut WorkRecord,
    stage: &LabelStage,
    paths: &[&[u8]],
) -> Result<Labeled> {
    use rustix::fs::{AtFlags, Mode, OFlags, open, unlinkat};
    if paths.is_empty() {
        return Ok(Labeled::Done);
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let src_fd = open(src, dir_flags, Mode::empty())
        .map_err(|e| TreeError::io(src, std::io::Error::from(e)))?;
    let dir_fd = open(dir, dir_flags, Mode::empty())
        .map_err(|e| TreeError::io(dir, std::io::Error::from(e)))?;
    validate_archived(&rec.archived)?;
    let archived_names: BTreeSet<String> = rec.archived.keys().cloned().collect();
    if !aside::undo_is_clean(dir, &dir_fd, &archived_names)? {
        return Err(TreeError::Invalid(format!(
            "{} keeps files of an earlier undo of a merge, and conflict separators were not labeled",
            dir.join(aside::HELD).display()
        )));
    }
    let expected_root = open(&stage.expected, dir_flags, Mode::empty())
        .map_err(|e| TreeError::io(&stage.expected, std::io::Error::from(e)))?;
    let labeled_root = open(&stage.labeled, dir_flags, Mode::empty())
        .map_err(|e| TreeError::io(&stage.labeled, std::io::Error::from(e)))?;

    let mut out = Labeled::Done;
    for &path in paths {
        let res = replace_one_labeled_file(
            src,
            &src_fd,
            dir,
            &dir_fd,
            rec,
            stage,
            &expected_root,
            &labeled_root,
            path,
        )?;
        if !matches!(res, Labeled::Done) {
            out = res;
            break;
        }
    }
    if let Some(m) = &mut rec.merging
        && m.restoring.take().is_some()
    {
        let _ = unlinkat(&dir_fd, aside::HELD, AtFlags::REMOVEDIR);
        write_work(dir, rec)?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn replace_one_labeled_file(
    src: &Path,
    src_fd: &std::os::fd::OwnedFd,
    dir: &Path,
    dir_fd: &std::os::fd::OwnedFd,
    rec: &mut WorkRecord,
    stage: &LabelStage,
    expected_root: &std::os::fd::OwnedFd,
    labeled_root: &std::os::fd::OwnedFd,
    path: &[u8],
) -> Result<Labeled> {
    use rustix::{
        fs::{Mode, OFlags, RenameFlags, fstat, mkdirat, openat, renameat_with},
        io::Errno,
    };
    let rel = os_path(path);
    let expected_path = stage.expected.join(&rel);
    let (mut expected_file, expected_st) =
        open_staged_regular(expected_root, &stage.expected, path)?;
    let expected_print = stream_print(&mut expected_file, &expected_st, &expected_path)?;
    let Some((labeled_parent, _)) = open_parent(labeled_root, &stage.labeled, path)? else {
        return Err(TreeError::Invalid(format!(
            "labeled file missing: {}",
            whole(path)
        )));
    };
    let Some((src_parent, name)) = open_parent(src_fd, src, path)? else {
        record_dirty(dir, rec, path)?;
        return Ok(Labeled::Changed(whole(path)));
    };
    let io_src = |e: Errno| TreeError::io(src, e.into());
    let parent_st = fstat(&src_parent).map_err(io_src)?;
    let full = src.join(&rel);
    if !regular_matches_expected(
        &src_parent,
        name.as_os_str(),
        &full,
        &mut expected_file,
        &expected_st,
        &expected_path,
    )? {
        record_dirty(dir, rec, path)?;
        return Ok(Labeled::Changed(whole(path)));
    }

    // Prepare durable aside directory `<dir>/undo` and journal `restoring` before moving.
    let undo_dir = dir.join(aside::HELD);
    match mkdirat(dir_fd, aside::HELD, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(TreeError::io(&undo_dir, std::io::Error::from(e))),
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let held_fd = openat(dir_fd, aside::HELD, dir_flags, Mode::empty())
        .map_err(|e| TreeError::io(&undo_dir, std::io::Error::from(e)))?;
    let held_name = aside::name_of(path);
    let held_path = undo_dir.join(&held_name);
    if let Some(m) = &mut rec.merging {
        let mut prints = Prints::new();
        prints.insert(path_key(path), expected_print.clone());
        m.restoring = Some(prints);
    }
    write_work(dir, rec)?;

    // Move worktree file aside after verifying its parent is still bound at `path`.
    #[cfg(test)]
    swap_point(SwapPoint::BeforeMove(path));
    if !parent_still_bound(src_fd, src, path, &parent_st)? {
        clear_restoring(dir, dir_fd, rec, path)?;
        record_dirty(dir, rec, path)?;
        return Ok(Labeled::Changed(whole(path)));
    }
    match renameat_with(
        &src_parent,
        name.as_os_str(),
        &held_fd,
        held_name.as_str(),
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(Errno::NOENT) => {
            clear_restoring(dir, dir_fd, rec, path)?;
            record_dirty(dir, rec, path)?;
            return Ok(Labeled::Changed(whole(path)));
        }
        Err(e) => {
            clear_restoring(dir, dir_fd, rec, path)?;
            return Err(TreeError::io(&full, std::io::Error::from(e)));
        }
    }

    // Verify both the moved inode and the parent binding before placing the labeled file.
    #[cfg(test)]
    swap_point(SwapPoint::AfterMove(path));
    let bound = parent_still_bound(src_fd, src, path, &parent_st)?;
    let intact = regular_matches_expected(
        &held_fd,
        OsStr::new(&held_name),
        &held_path,
        &mut expected_file,
        &expected_st,
        &expected_path,
    )?;
    if !bound || !intact {
        record_dirty(dir, rec, path)?;
        return restore_held(
            dir,
            dir_fd,
            rec,
            &held_fd,
            &held_name,
            &src_parent,
            name.as_os_str(),
            path,
            &mut expected_file,
            &expected_st,
            &expected_path,
            &expected_print,
        );
    }

    // Place the labeled file without overwriting anything new in the vacant slot.
    #[cfg(test)]
    swap_point(SwapPoint::BeforePlace(path));
    if !parent_still_bound(src_fd, src, path, &parent_st)? {
        record_dirty(dir, rec, path)?;
        return restore_held(
            dir,
            dir_fd,
            rec,
            &held_fd,
            &held_name,
            &src_parent,
            name.as_os_str(),
            path,
            &mut expected_file,
            &expected_st,
            &expected_path,
            &expected_print,
        );
    }
    match renameat_with(
        &labeled_parent,
        name.as_os_str(),
        &src_parent,
        name.as_os_str(),
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            record_dirty(dir, rec, path)?;
            match discard_if_untouched(
                dir,
                rec,
                &held_fd,
                &held_name,
                &held_path,
                &mut expected_file,
                &expected_st,
                &expected_path,
                &expected_print,
                path,
                false,
            )? {
                Discard::Removed => {
                    clear_restoring(dir, dir_fd, rec, path)?;
                    return Ok(Labeled::Changed(whole(path)));
                }
                Discard::Kept(kept_at) => {
                    return Err(TreeError::Invalid(format!(
                        "the conflicted file {} changed while labeling conflict separators, and its moved copy is kept at {}",
                        whole(path),
                        kept_at.display()
                    )));
                }
            }
        }
        Err(e) => {
            record_dirty(dir, rec, path)?;
            let _ = restore_held(
                dir,
                dir_fd,
                rec,
                &held_fd,
                &held_name,
                &src_parent,
                name.as_os_str(),
                path,
                &mut expected_file,
                &expected_st,
                &expected_path,
                &expected_print,
            )?;
            return Err(TreeError::io(&full, std::io::Error::from(e)));
        }
    }

    // Immediately verify and unlink this file's aside before moving on. Never overwrite the
    // placed file or delete an edited aside inode.
    #[cfg(test)]
    swap_point(SwapPoint::AfterPlace(path));
    match discard_if_untouched(
        dir,
        rec,
        &held_fd,
        &held_name,
        &held_path,
        &mut expected_file,
        &expected_st,
        &expected_path,
        &expected_print,
        path,
        false,
    )? {
        Discard::Removed => {}
        Discard::Kept(kept_at) => {
            record_dirty(dir, rec, path)?;
            return Err(TreeError::Invalid(format!(
                "the conflicted file {} was modified while labeling conflict separators; its edited copy is kept at {}",
                whole(path),
                kept_at.display()
            )));
        }
    }
    if !parent_still_bound(src_fd, src, path, &parent_st)? {
        clear_restoring(dir, dir_fd, rec, path)?;
        record_dirty(dir, rec, path)?;
        return Ok(Labeled::Changed(whole(path)));
    }
    Ok(Labeled::Done)
}

/// The commits `MERGE_HEAD` names; `None` with no merge in progress.
pub(crate) fn merge_heads(git_dir: &Path) -> Result<Option<Vec<String>>> {
    let p = git_dir.join("MERGE_HEAD");
    let text = match crate::read_regular(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(TreeError::io(&p, e)),
    };
    let heads: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    for h in &heads {
        crate::check_head(h)
            .map_err(|_| TreeError::Invalid("MERGE_HEAD holds an invalid commit".into()))?;
    }
    Ok(Some(heads))
}

/// SHA-256 of a file's bytes; `None` when it does not exist.
fn file_hash(p: &Path) -> Result<Option<String>> {
    use sha2::{Digest, Sha256};
    match std::fs::read(p) {
        Ok(b) => Ok(Some(format!("{:x}", Sha256::digest(&b)))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(p, e)),
    }
}

/// A path git printed, as the path it names.
fn os_path(p: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(p))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(p).into_owned())
    }
}

/// A path's exact bytes as text, for the journal.
fn path_key(path: &[u8]) -> String {
    path.escape_ascii().to_string()
}

/// Asked right before the first change of a merge-again.
fn still(wanted: impl Fn() -> bool) -> Result<()> {
    if wanted() {
        return Ok(());
    }
    Err(TreeError::Invalid(
        "the command that asked is gone, and nothing was changed".into(),
    ))
}

/// The directories of `path`, as Git names them.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = path.iter().enumerate().filter(|(_, b)| **b == b'/');
    ends.map(move |(at, _)| &path[..at])
}

/// The refusal to undo a merge that somebody has worked on.
fn not_undone(edited: &BTreeSet<Vec<u8>>) -> TreeError {
    TreeError::Invalid(format!(
        "somebody changed files of a merge of main that the role began, and it was not undone: {}",
        named(edited)
    ))
}

fn named(paths: &BTreeSet<Vec<u8>>) -> Named {
    let mut names = Named::default();
    for p in paths {
        names.push(&String::from_utf8_lossy(p));
    }
    names
}

/// What Git would remove to write `file`, with all that it holds: a directory in its place,
/// or something else where a directory of its path belongs.
fn obstacle(src: &Path, file: &Path) -> Result<Option<String>> {
    let mut at = PathBuf::new();
    let mut parts = file.components().peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        match std::fs::symlink_metadata(src.join(&at)) {
            Ok(m) if m.is_dir() == parts.peek().is_none() => {
                return Ok(Some(at.to_string_lossy().into_owned()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(TreeError::io(&src.join(&at), e)),
        }
    }
    Ok(None)
}

/// A conflict marker of `size`: that many `<`, `>` or `|`, then a space or the line end.
fn is_marker(text: &str, size: usize) -> bool {
    b"<>|".iter().any(|&c| {
        let b = text.as_bytes();
        b.len() >= size && b[..size].iter().all(|&x| x == c) && (b.len() == size || b[size] == b' ')
    })
}

/// The objects of the unmerged paths, by path and stage.
type Stages = BTreeMap<Vec<u8>, BTreeMap<String, String>>;

/// A file in which the merge left conflicts, as Git holds it.
struct Written {
    path: Vec<u8>,
    mode: String,
    object: String,
    /// The sizes of its markers.
    sizes: std::collections::BTreeSet<usize>,
}

/// What came of labeling the separators of a merge.
#[derive(Debug, PartialEq, Eq)]
enum Labeled {
    Done,
    /// This file, or a side of it, is over [`MAX_LABELED`].
    TooLarge(String),
    /// This conflicted file no longer matched the merge output on disk, so it was not overwritten.
    Changed(String),
}

/// The lines of a text, each without its end.
type Lines<'a> = Vec<&'a [u8]>;

fn lines_of(text: &[u8]) -> Lines<'_> {
    if text.is_empty() {
        return vec![];
    }
    text.strip_suffix(b"\n")
        .unwrap_or(text)
        .split(|b| *b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect()
}

/// What tells the markers of one merge. A moved file keeps the size of its old path, and Git
/// adds to the size where both sides renamed a file.
struct Labels {
    /// The names behind the markers: the merged commits, and the common bases.
    heads: Vec<String>,
    bases: Vec<String>,
    /// The sizes that the merge used. Where they are not known, any counts.
    sizes: Option<std::collections::BTreeSet<usize>>,
}

impl Labels {
    /// The sizes in `text` of the conflicts: of a line that opens one and a later line that
    /// closes it. The text is not held, and a marker can have any length.
    fn written(
        &self,
        text: impl std::io::BufRead,
    ) -> std::io::Result<std::collections::BTreeSet<usize>> {
        /// More than the longest commit ID and the colon after it.
        const LABEL: usize = 80;
        let mut opened = std::collections::BTreeSet::new();
        let mut sizes = std::collections::BTreeSet::new();
        // Of the line so far: its sign, how many of it, and what follows the space.
        let mut sign: Option<u8> = None;
        let mut size = 0;
        let mut label: Option<Vec<u8>> = None;
        let mut starts = true;
        // The last line can lack its end.
        for byte in text.bytes().chain([Ok(b'\n')]) {
            let byte = byte?;
            if byte == b'\n' {
                if let (Some(c), Some(label)) = (sign, label.take())
                    && self.names(char::from(c), &String::from_utf8_lossy(&label))
                {
                    if c == b'<' {
                        opened.insert(size);
                    } else if opened.contains(&size) {
                        sizes.insert(size);
                    }
                }
                (sign, size, starts) = (None, 0, true);
            } else if let Some(label) = &mut label {
                if label.len() < LABEL {
                    label.push(byte);
                }
            } else if starts && (byte == b'<' || byte == b'>') {
                (sign, size, starts) = (Some(byte), 1, false);
            } else if sign == Some(byte) {
                size += 1;
            } else if sign.is_some() && byte == b' ' {
                label = Some(vec![]);
            } else {
                (sign, starts) = (None, false);
            }
        }
        Ok(sizes)
    }

    /// The sign and the size of a marker line that Git wrote.
    fn sign(&self, line: &[u8], sizes: &std::collections::BTreeSet<usize>) -> Option<(u8, usize)> {
        let sign = line.first().copied().filter(|c| b"<>|".contains(c))?;
        let size = self.labeled(&String::from_utf8_lossy(line))?;
        sizes.contains(&size).then_some((sign, size))
    }

    /// The paths that the markers of the conflicts in `text` name: each one for the common
    /// base, as a side's text in a conflict can have such a line too, and the one for main.
    /// Git writes them where the sides have the file at different paths.
    fn paths<'a>(
        &self,
        text: &'a [u8],
        sizes: &std::collections::BTreeSet<usize>,
    ) -> (Vec<&'a [u8]>, Option<&'a [u8]>) {
        /// More than a path that Git can check out.
        const LONGEST: usize = 4096;
        let path = |line: &'a [u8]| {
            let at = line.iter().position(|b| *b == b':')?;
            Some(&line[at + 1..]).filter(|p| p.len() <= LONGEST && !p.contains(&0))
        };
        let (mut common, mut theirs) = (vec![], None);
        let mut open = BTreeMap::<usize, Vec<&'a [u8]>>::new();
        for line in lines_of(text) {
            match self.sign(line, sizes) {
                Some((b'<', size)) => {
                    open.entry(size).or_default();
                }
                Some((b'|', size)) => {
                    if let Some(named) = open.get_mut(&size) {
                        named.extend(path(line));
                    }
                }
                Some((_, size)) => {
                    if let Some(named) = open.remove(&size) {
                        common.extend(named);
                        theirs = theirs.or(path(line));
                    }
                }
                None => {}
            }
        }
        (common, theirs)
    }

    /// `text` with `head` behind the separator of each conflict; none where it has none.
    /// `sides` are the texts of the common base and of main, where they are known.
    fn separated(
        &self,
        text: &[u8],
        sizes: &std::collections::BTreeSet<usize>,
        head: &str,
        sides: Option<(&[u8], &[u8])>,
    ) -> Option<Vec<u8>> {
        let lines = lines_of(text);
        let sides = sides.map(|(common, theirs)| (lines_of(common), lines_of(theirs)));
        let mut separators = std::collections::BTreeSet::new();
        // The open conflicts by their sizes, as a merge of a merged text has one in another:
        // the line after the last marker, and whether that one began the common base's part.
        // From there on, another such line is a side's text.
        let mut open = BTreeMap::<usize, (usize, bool)>::new();
        for (i, line) in lines.iter().enumerate() {
            let Some((sign, size)) = self.sign(line, sizes) else {
                continue;
            };
            match (sign, open.get(&size).copied()) {
                (b'<', None | Some((_, false))) => {
                    open.insert(size, (i + 1, false));
                }
                (b'|', Some((_, false))) => {
                    open.insert(size, (i + 1, true));
                }
                (b'>', Some((from, _))) => {
                    let found = separators_of(&lines[from..i], size, sides.as_ref());
                    separators.extend(found.into_iter().map(|at| from + at));
                    open.remove(&size);
                }
                _ => {}
            }
        }
        if separators.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(text.len() + separators.len() * (head.len() + 1));
        for (i, line) in text.split_inclusive(|b| *b == b'\n').enumerate() {
            if separators.contains(&i) {
                let signs = line.iter().take_while(|b| **b == b'=').count();
                out.extend_from_slice(&line[..signs]);
                out.push(b' ');
                out.extend_from_slice(head.as_bytes());
                out.extend_from_slice(&line[signs..]);
            } else {
                out.extend_from_slice(line);
            }
        }
        Some(out)
    }

    /// `<<< HEAD`, `>>> <merged commit>`, `||| <common base>`, or the `=== <merged commit>`
    /// that the role labels, in a size that the merge used.
    fn mark(&self, text: &str) -> bool {
        self.labeled(text)
            .is_some_and(|n| self.sizes.as_ref().is_none_or(|sizes| sizes.contains(&n)))
    }

    /// The size of a marker line with a label of this merge, which `:<path>` can follow.
    fn labeled(&self, text: &str) -> Option<usize> {
        let c = text.chars().next().filter(|c| "<>|=".contains(*c))?;
        let rest = text.trim_start_matches(c);
        let label = rest.strip_prefix(' ')?;
        self.names(c, label).then_some(text.len() - rest.len())
    }

    /// Whether this merge writes `label` behind a marker of the sign `c`.
    fn names(&self, c: char, label: &str) -> bool {
        let name = label.split(':').next().unwrap_or(label).trim_end();
        match c {
            '<' => name == "HEAD",
            '>' | '=' => self.heads.iter().any(|h| h == name),
            // Git shortens the one base, and has a fixed name for none or several.
            _ => {
                ["merged common ancestors", "empty tree"].contains(&name)
                    || (name.len() >= 4 && self.bases.iter().any(|b| b.starts_with(name)))
            }
        }
    }
}

/// How many of the first lines of `part` are somewhere in `text`, one after the other. Each
/// text is passed once (Knuth, Morris and Pratt).
fn longest_start(part: &[&[u8]], text: &[&[u8]]) -> usize {
    // For each start of `part`: the longest shorter one that it ends with.
    let mut shorter = vec![0; part.len()];
    let mut n = 0;
    for i in 1..part.len() {
        while n > 0 && part[i] != part[n] {
            n = shorter[n - 1];
        }
        if part[i] == part[n] {
            n += 1;
        }
        shorter[i] = n;
    }
    let (mut n, mut longest) = (0, 0);
    for line in text {
        if longest == part.len() {
            break;
        }
        while n > 0 && *line != part[n] {
            n = shorter[n - 1];
        }
        if *line == part[n] {
            n += 1;
        }
        longest = longest.max(n);
    }
    longest
}

/// Where the separator is in `lines`, a conflict from the common base's part to the end of
/// main's. A side's text can have the same line: Git's is the one with lines of the base
/// before it and lines of main after it. Where that does not tell, each such line counts: a
/// label too many is refused and removed, and a separator without one would be committed.
fn separators_of(
    lines: &[&[u8]],
    size: usize,
    sides: Option<&(Lines<'_>, Lines<'_>)>,
) -> Vec<usize> {
    let all: Vec<usize> = (0..lines.len())
        .filter(|i| lines[*i].len() == size && lines[*i].iter().all(|b| *b == b'='))
        .collect();
    let Some((common, theirs)) = sides.filter(|_| all.len() > 1) else {
        return all;
    };
    // What the base has of the start, it has of each shorter start too; so has main of the end.
    let before = longest_start(lines, common);
    let (mut end, mut theirs) = (lines.to_vec(), theirs.clone());
    end.reverse();
    theirs.reverse();
    let after = longest_start(&end, &theirs);
    let fit: Vec<usize> = all
        .iter()
        .copied()
        .filter(|i| *i <= before && lines.len() - i - 1 <= after)
        .collect();
    if fit.is_empty() { all } else { fit }
}

/// The pathspecs of everything but `paths`, for the end of a command; nothing where there
/// are none.
fn all_but<'a>(paths: impl Iterator<Item = &'a String>) -> Vec<String> {
    let but: Vec<_> = paths
        .map(|p| format!(":(top,exclude,literal){p}"))
        .collect();
    if but.is_empty() {
        return but;
    }
    let all = ["--", ":/"].map(str::to_owned);
    all.into_iter().chain(but).collect()
}

#[cfg(test)]
#[test]
fn pathspecs_follow_a_command_only_where_a_path_is_left_out() {
    assert!(all_but([].iter()).is_empty());
    assert_eq!(
        all_but(["dep".to_owned()].iter()),
        ["--", ":/", ":(top,exclude,literal)dep"]
    );
}

/// `git` arguments with the write-safety settings first.
pub(crate) fn args(rest: &[&str]) -> Vec<String> {
    SAFE.iter().chain(rest).map(|s| s.to_string()).collect()
}

/// [`args`] for a command that takes paths too.
fn os_args(rest: &[&str]) -> Vec<std::ffi::OsString> {
    args(rest).into_iter().map(Into::into).collect()
}

/// The operation in progress in a checkout's git directory.
pub(crate) fn operation(git_dir: &Path) -> Option<&'static str> {
    [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ]
    .into_iter()
    .find(|(f, _)| std::fs::symlink_metadata(git_dir.join(f)).is_ok())
    .map(|(_, op)| op)
}

fn recover_owed(
    rec: &mut WorkRecord,
    j: &Journal,
    mut holds: impl FnMut(&str) -> Result<bool>,
    pin: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let replaces = match &rec.pending {
        None => true,
        Some(p) => holds(p)?,
    };
    if let Some(p) = &rec.pushed {
        holds(p)?;
    }
    if !replaces {
        return Err(TreeError::Invalid(format!(
            "the journaled commit {} lacks the owed {}",
            j.commit,
            rec.pending.as_deref().unwrap_or_default()
        )));
    }
    pin(&j.commit)?;
    rec.pending = Some(j.commit.clone());
    rec.committing = None;
    Ok(())
}

#[cfg(test)]
#[test]
fn recovery_keeps_the_journal_until_ancestry_and_the_pin_succeed() {
    let j = Journal {
        commit: "next".into(),
        parent: "parent".into(),
        merged: vec![],
        index: None,
        settles: false,
        pins: false,
    };
    let original = WorkRecord {
        pending: Some("owed".into()),
        pushed: Some("remote".into()),
        committing: Some(j.clone()),
        ..Default::default()
    };
    for failure in ["owed", "remote", "diverged", "pin", "none"] {
        let mut rec = original.clone();
        let mut calls = vec![];
        let mut pinned = false;
        let result = recover_owed(
            &mut rec,
            &j,
            |at| {
                calls.push(at.to_owned());
                if failure == at {
                    return Err(TreeError::Invalid("lookup".into()));
                }
                Ok(failure != "diverged")
            },
            |id| {
                assert_eq!(id, "next");
                if failure == "pin" {
                    return Err(TreeError::Invalid("update-ref".into()));
                }
                pinned = true;
                Ok(())
            },
        );
        assert_eq!(result.is_ok(), failure == "none");
        assert_eq!(pinned, result.is_ok());
        if pinned {
            assert_eq!(calls, ["owed", "remote"]);
            assert_eq!(rec.pending.as_deref(), Some("next"));
            assert!(rec.committing.is_none());
        } else {
            assert_eq!(rec, original);
        }
    }
}

#[cfg(test)]
mod tests;

#[test]
fn locked_head_keeps_the_journal_and_only_the_matching_merge_is_finished() {
    let f = crate::scripted::fixture();
    let src = f.dir.join("src");
    let git = src.join(".git");
    let head = "b".repeat(40);
    let merged = "c".repeat(40);
    let j = Journal {
        commit: head.clone(),
        parent: f.file.start.clone(),
        merged: vec![merged.clone()],
        index: None,
        settles: false,
        pins: false,
    };
    let mut rec = WorkRecord {
        committing: Some(j.clone()),
        ..Default::default()
    };
    std::fs::write(git.join("index.lock"), "busy").unwrap();
    assert!(CheckoutLocks::take(&git).unwrap().is_none());
    std::fs::remove_file(git.join("index.lock")).unwrap();
    let mut locks = CheckoutLocks::take(&git).unwrap().unwrap();
    std::fs::write(git.join("HEAD.lock"), "busy").unwrap();
    f.script
        .expect(&[("rev-parse --verify refs/heads/topic", 0, &head)]);
    let rules = Rules::new().unwrap();
    assert!(
        f.trees
            .finish_journal(
                &f.dir, &src, &git, "topic", &j, &mut rec, &mut locks, &rules
            )
            .is_err()
    );
    assert_eq!(rec.committing.as_ref(), Some(&j));
    let staged = git.join("prepared");
    std::fs::write(&staged, "new index").unwrap();
    for (other, unmerged) in [(true, false), (false, true), (false, false)] {
        std::fs::write(git.join("MERGE_HEAD"), if other { &head } else { &merged }).unwrap();
        f.script
            .expect(&[("ls-files -u -z", 0, if unmerged { "conflict" } else { "" })]);
        f.trees
            .finish_moved(&src, &git, &j, Some(&staged), &locks, Until::Push)
            .unwrap();
        assert_eq!(git.join("MERGE_HEAD").exists(), other || unmerged);
        assert_eq!(git.join("index").exists(), !other && !unmerged);
    }
    assert_eq!(
        std::fs::read_to_string(git.join("index")).unwrap(),
        "new index"
    );
    f.script.done();
}
