//! One turn: where it runs, preparing its tree, running the adapter, judging the result.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hgl_ai_config::RetryCause;
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Kind, Note, Role, Runtime, Seat, TaskClass, TaskKey, TreeRecord};
use hgl_ai_tree::{Create, Refresh, TASK_FILE};
use tokio::sync::watch;

use crate::adapter::capture::Capture;
use crate::adapter::{self, Parser, TurnInput};
use crate::bus::BusApi;
use crate::lock::{self, FileLock};
use crate::proc::{self, Ended, Limits, Stop, TreeId, TreeSlot};
use crate::record::{self, Draft};
use crate::{Bridge, IssueTitle, SeatRt, prompt};

/// PR numbers explicitly named in this task's notes, bounded before GitHub lookups.
fn named_prs(notes: &[(u64, u64, Note)], repo: &str) -> Vec<u64> {
    let prefix = format!("{repo}#");
    let mut numbers = Vec::new();
    for (_, _, note) in notes {
        for word in note.body.split_whitespace() {
            let word = word
                .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '.' | ':' | ';'));
            let digits = word
                .strip_prefix(&prefix)
                .or_else(|| word.strip_prefix('#'));
            if let Some(n) = digits
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|n| *n > 0)
                && !numbers.contains(&n)
            {
                numbers.push(n);
                if numbers.len() == 16 {
                    return numbers;
                }
            }
        }
    }
    numbers
}

/// The prep-failed text for a task-PR lookup that failed: the step and its error, as the
/// lookup reported them (hgl-ai#1215).
fn task_pr_error(why: &str) -> String {
    format!("could not check whether the task is a PR: {why}")
}

fn candidate_head(
    lookup: &dyn IssueTitle,
    repo: &str,
    issue: u64,
    branch: &str,
    prs: &[u64],
) -> std::result::Result<Option<String>, String> {
    if let Some(head) = lookup.task_branch_head(repo, issue, branch)? {
        return Ok(Some(head));
    }
    for &pr in prs {
        if pr != issue
            && let Some((name, head)) = lookup.task_pr(repo, pr)?
            && name == branch
        {
            return Ok(Some(head));
        }
    }
    Ok(None)
}

/// What lets a tree's checkout replace its recorded branch.
enum Adoption {
    /// An open task PR on the checked-out branch, at this exact head.
    Pr(String),
    /// The recorded branch's PR has merged: the checkout's own task branch follows it
    /// (hgl-ai#1094).
    Merged,
}

/// `candidate`'s proof: an open task PR, else the merged PR, and no open one, of the
/// recorded `registered` branch. A failed lookup is no proof.
fn adoption_proof(
    lookup: &dyn IssueTitle,
    repo: &str,
    issue: u64,
    candidate: &str,
    prs: &[u64],
    registered: Option<&str>,
) -> Option<Adoption> {
    if let Ok(Some(head)) = candidate_head(lookup, repo, issue, candidate, prs) {
        return Some(Adoption::Pr(head));
    }
    let registered = registered.filter(|b| *b != candidate)?;
    // Done: a merged PR, and none open on the branch since.
    (matches!(lookup.branch_merged(repo, registered), Ok(true))
        && matches!(lookup.open_branch_head(repo, registered), Ok(None)))
    .then_some(Adoption::Merged)
}

/// Where a turn runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// `<work_root>/<seat>/_inbox`: notes that belong to no tree of the seat.
    Inbox,
    Tree {
        task: TaskKey,
        review: bool,
    },
}

impl Target {
    pub fn task(&self) -> Option<&TaskKey> {
        match self {
            Target::Inbox => None,
            Target::Tree { task, .. } => Some(task),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Inbox => f.write_str("the inbox directory"),
            Target::Tree {
                task,
                review: false,
            } => write!(f, "{}#{}", task.repo, task.issue),
            Target::Tree { task, review: true } => {
                write!(f, "the review tree of {}#{}", task.repo, task.issue)
            }
        }
    }
}

/// A note's target, and the tree it asks to create.
pub struct Plan {
    pub target: Target,
    pub create: Option<Create>,
}

/// Of a group's creates, by the stream sequence of the note asking, whatever order they
/// arrived in (a naked note comes back after later ones): the review sent last (the latest
/// head), else the latest PR verdict's branch with every verdict head to check, else
/// the implement sent first. A new implementor tree still starts at the earliest
/// creating note's sequence.
pub fn choose_create(creates: Vec<(u64, Option<Create>)>) -> Option<(u64, Create)> {
    let mut review: Option<(u64, Create)> = None;
    let mut implement: Option<(u64, Create)> = None;
    let mut pr = None;
    let mut verdict_heads = Vec::new();
    let mut first = u64::MAX;
    for (seq, c) in creates {
        if c.is_some() {
            first = first.min(seq);
        }
        match c {
            Some(c @ Create::Review { .. }) if review.as_ref().is_none_or(|(s, _)| seq > *s) => {
                review = Some((seq, c))
            }
            Some(c @ Create::Implement { .. })
                if implement.as_ref().is_none_or(|(s, _)| seq < *s) =>
            {
                implement = Some((seq, c))
            }
            Some(Create::PullRequest {
                branch,
                base,
                verdict_heads: heads,
            }) => {
                verdict_heads.extend(heads);
                if pr.as_ref().is_none_or(|(s, _, _)| seq > *s) {
                    pr = Some((seq, branch, base));
                }
            }
            _ => {}
        }
    }
    review
        .or_else(|| {
            pr.map(|(_, branch, base)| {
                (
                    first,
                    Create::PullRequest {
                        branch,
                        verdict_heads,
                        base,
                    },
                )
            })
        })
        .or(implement)
}

/// A task's class and the stream sequence of the note that set it (PROTO-21).
pub type Classed = (Option<TaskClass>, Option<u64>);

/// The task's class after these notes (docs/roles.md §3), in stream order: an `assign`
/// sets it (triage may reclass a task by assigning it again); a `sendback` only moves it up
/// (ROLE-15). A note no newer than the one that last set it (an older note delivered again,
/// in this turn or a later one) changes nothing. The note at `made_by` made the tree of a
/// task that moved here (a `sendback --to` this seat): its class sets the class, as an
/// `assign` would, over the record it moved from.
pub fn task_class(recorded: Classed, notes: &[(u64, u64, Note)], made_by: Option<u64>) -> Classed {
    let mut by_seq: Vec<&(u64, u64, Note)> = notes.iter().collect();
    by_seq.sort_by_key(|(seq, _, _)| *seq);
    by_seq.iter().fold(recorded, |(c, at), (seq, _, n)| {
        if at.is_some_and(|a| *seq <= a) {
            return (c, at);
        }
        match (n.kind, n.class) {
            (_, Some(new)) if made_by == Some(*seq) => (Some(new), Some(*seq)),
            (Kind::Assign, Some(new)) => (Some(new), Some(*seq)),
            (Kind::Sendback, Some(new)) if c.is_none_or(|c| new > c) => (Some(new), Some(*seq)),
            _ => (c, at),
        }
    })
}

/// The task's class in these `HGL_TREES` records: of its implementor trees on any host and
/// seat, the one a note set last, by stream sequence (as `TreeRecord::merge_held` orders it).
pub fn newest_class(recs: &[TreeRecord], task: &TaskKey) -> Classed {
    recs.iter()
        .filter(|r| &r.task == task && !r.review && r.class.is_some())
        .max_by_key(|r| (r.class_seq, r.created_at.clone()))
        .map_or((None, None), |r| (r.class, r.class_seq))
}

/// Where a kept implementor tree's class starts from when a turn brings it newer handoffs
/// (`handoffs`, hgl-ai#55), and the note that moved the task here, if one did. The start is
/// the newer, by stream sequence, of its own class (`own`) and the task's in `recs`, so the
/// class follows the newest handoff and its sequence never goes back. When another tree of
/// the task took a handoff after this tree's last (`own_handoff`) and before the newest of
/// `handoffs`, the task was there in between: the first of `handoffs` after the latest such
/// handoff moved it back, and its class sets the class, as for a tree made anew (the first
/// by sequence, as [`choose_create`] picks, and as turns one note at a time would).
pub fn reused_start(
    own: Classed,
    own_handoff: Option<u64>,
    own_key: &str,
    recs: &[TreeRecord],
    task: &TaskKey,
    handoffs: &[u64],
) -> (Classed, Option<u64>) {
    let newest = newest_class(recs, task);
    let from = if newest.1 > own.1 { newest } else { own };
    let Some(&last) = handoffs.iter().max() else {
        return (from, None);
    };
    let between = recs
        .iter()
        .filter(|r| &r.task == task && !r.review && r.key() != own_key)
        .filter_map(|r| r.handoff_seq.or(r.seq))
        .filter(|h| *h < last && own_handoff.is_none_or(|o| *h > o))
        .max();
    let made_by = between.and_then(|b| handoffs.iter().copied().filter(|h| *h > b).min());
    (from, made_by)
}

/// The stream sequence of the newest `assign` or `sendback` among these notes: a handoff
/// that moved the task to this seat (PROTO-21).
pub fn newest_handoff(notes: &[(u64, u64, Note)]) -> Option<u64> {
    handoffs(notes).max()
}

/// The stream sequences of the `assign` and `sendback` notes among these.
fn handoffs(notes: &[(u64, u64, Note)]) -> impl Iterator<Item = u64> + '_ {
    notes
        .iter()
        .filter(|(_, _, n)| matches!(n.kind, Kind::Assign | Kind::Sendback))
        .map(|(seq, _, _)| *seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#1215: the prep-failed note carries the step and its error.
    #[test]
    fn a_failed_task_pr_lookup_reports_its_step_and_error() {
        assert_eq!(
            task_pr_error("PR lookup: unexpected response from pull request: no head.sha"),
            "could not check whether the task is a PR: PR lookup: unexpected response from \
             pull request: no head.sha"
        );
    }

    #[test]
    fn the_newest_handoff_is_an_assign_or_sendback() {
        let n = |seq, kind| classed(seq, kind, None);
        assert_eq!(newest_handoff(&[]), None);
        assert_eq!(
            newest_handoff(&[
                n(3, Kind::Assign),
                n(9, Kind::Approved),
                n(5, Kind::Sendback)
            ]),
            Some(5)
        );
        assert_eq!(newest_handoff(&[n(9, Kind::Question)]), None);
    }

    /// hgl-ai#1129: a provider's short flag value (`CLAUDE_CODE_ATTRIBUTION_HEADER=0`)
    /// must not corrupt the session id a turn records; the saved id resumes unchanged.
    #[test]
    fn a_short_flag_value_leaves_the_saved_session_id_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let task = hgl_ai_tree::TaskFile {
            seat: Seat::new("w32").unwrap(),
            repo: "hgl-ai".into(),
            issue: 1129,
            review: false,
            head: None,
            branch: Some("codex/q1129-fix".into()),
            base: "origin/main".into(),
            main: None,
            start: "c".repeat(40),
            created_at: "20261205T000000Z".into(),
            conflicts: Vec::new(),
            sessions: Default::default(),
            seq: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            handoff_seq: None,
            assign_done_seq: None,
            local_branch: None,
        };
        hgl_ai_tree::write_task(dir.path(), &task).unwrap();
        // The masker a provider launch builds: every secret-shaped value of the provider
        // goes through `Masker::add`, the flag `0` among them.
        let mut masker = proc::Masker::default();
        masker.add(b"0");
        masker.add(b"fake-token-123456789");
        let id = "16ce0b0c-0d4f-4a1e-8f0a-9d3e5f7a1bc0";
        let mut parser = Parser::new(Runtime::Claude);
        for line in [
            format!(r#"{{"type":"system","session_id":"{id}"}}"#),
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"session_id":"{id}"}}"#
            ),
        ] {
            parser.line(&masker.line(&line));
        }
        let parsed = parser.finish(true, "");
        assert_eq!(
            parsed.session_id.as_deref(),
            Some(id),
            "the stream reached the parser intact"
        );
        save_session(dir.path(), "claude", parsed.session_id.as_deref().unwrap()).unwrap();
        let saved = hgl_ai_tree::read_task(dir.path()).unwrap().sessions["claude"].clone();
        assert_eq!(saved, id, "the saved id is the session's id");
        let resolved = hgl_ai_config::Resolved {
            runtime: Runtime::Claude,
            profile: None,
            family: hgl_ai_proto::Family::Claude,
            model: "claude-opus-5-5".into(),
            effort: None,
        };
        let writable: Vec<PathBuf> = Vec::new();
        let input = TurnInput {
            prompt: "P",
            resolved: &resolved,
            resume: Some(&saved),
            cwd: dir.path(),
            writable: &writable,
            capture: false,
        };
        let args: Vec<String> = adapter::command(Path::new("claude"), &input)
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(args[at + 1], id, "--resume carries the saved id unchanged");
    }

    /// hgl-ai#55: a kept tree's class follows the newest record, and the handoff that moved
    /// the task back from another tree sets it.
    #[test]
    fn a_kept_tree_starts_from_the_newest_class() {
        use TaskClass::*;
        let task = TaskKey {
            repo: "demo".into(),
            issue: 41,
        };
        let rec = |who: &str, class, class_seq, handoff_seq| TreeRecord {
            host: "build-1".into(),
            seat: hgl_ai_proto::Seat::new(who).unwrap(),
            task: task.clone(),
            review: false,
            path: String::new(),
            branch: None,
            created_at: "20261128T000000Z".into(),
            size_bytes: 0,
            families: Vec::new(),
            class,
            class_seq,
            seq: handoff_seq,
            handoff_seq,
            assign_done_seq: None,
        };
        let w1 = rec("w1", Some(Simple), Some(3), Some(3));
        let w2 = rec("w2", Some(Complex), Some(7), Some(7));
        let own = (w1.class, w1.class_seq);
        let start =
            |recs: &[TreeRecord], h| reused_start(own, Some(3), &w1.key(), recs, &task, &[h]);
        // Moved to w2 at 7, back at 9: w2's class, and the note at 9 moved it.
        let both = [w1.clone(), w2.clone()];
        assert_eq!(start(&both, 9), ((Some(Complex), Some(7)), Some(9)));
        let sb = |seq, c| classed(seq, Kind::Sendback, c);
        let (from, made_by) = start(&both, 9);
        assert_eq!(
            task_class(from, &[sb(9, None)], made_by),
            (Some(Complex), Some(7)),
            "no class: the interim tree's"
        );
        assert_eq!(
            task_class(from, &[sb(9, Some(Standard))], made_by),
            (Some(Standard), Some(9)),
            "the move's class sets it"
        );
        // Never moved: its own, and a lower sendback leaves it.
        assert_eq!(start(std::slice::from_ref(&w1), 9), (own, None));
        assert_eq!(start(&[], 9), (own, None), "the hub unread");
        // A note older than the other tree's handoff moved nothing, and the class keeps
        // the newer sequence, so the old note changes nothing.
        let (from, made_by) = start(&both, 5);
        assert_eq!((from, made_by), ((Some(Complex), Some(7)), None));
        assert_eq!(task_class(from, &[sb(5, Some(Standard))], made_by), from);
        // The own record newer than the other's: kept.
        let w2_old = rec("w2", Some(Complex), Some(2), Some(2));
        assert_eq!(start(&[w1.clone(), w2_old], 9), (own, None));
        // r1's batches on PR 75: the first handoff after w2's moved it back, as one note at a
        // time would, whatever came after it in the batch.
        let batch = |hs: &[u64]| reused_start(own, Some(3), &w1.key(), &both, &task, hs);
        let (from, made_by) = batch(&[11, 9]);
        assert_eq!(made_by, Some(9));
        assert_eq!(
            task_class(from, &[sb(9, None), sb(11, Some(Simple))], made_by),
            (Some(Complex), Some(7)),
            "a lower sendback after the move does not move it down"
        );
        let (from, made_by) = batch(&[9, 11]);
        assert_eq!(
            task_class(from, &[sb(9, Some(Standard)), sb(11, None)], made_by),
            (Some(Standard), Some(9)),
            "the move's own class"
        );
        assert_eq!(batch(&[]), ((Some(Complex), Some(7)), None));
        // r1's minor 3: a tree whose first turn never finished has no handoff yet; the note
        // that made it, delivered again, still moved the task.
        assert_eq!(
            reused_start(own, None, &w1.key(), &both, &task, &[9]).1,
            Some(9)
        );
        // Its own record again in the listing is not another tree.
        assert_eq!(
            start(&[rec("w1", Some(Simple), Some(3), Some(8))], 9),
            (own, None)
        );
    }

    #[test]
    fn notes_name_prs_only_in_the_same_repository() {
        let mut n = classed(1, Kind::Note, None);
        n.2.body = "Review demo#41, #42 and other/demo#43; #42.".into();
        assert_eq!(named_prs(&[n], "demo"), vec![41, 42]);
    }

    fn classed(seq: u64, kind: Kind, class: Option<TaskClass>) -> (u64, u64, Note) {
        let s = |x: &str| hgl_ai_proto::Seat::new(x).unwrap();
        let mut n = Note::new(s("claude"), s("w1"), kind, "x");
        n.class = class;
        (seq, 1, n)
    }

    #[test]
    fn assign_sets_the_class_and_a_sendback_only_moves_it_up() {
        use TaskClass::*;
        let a = |seq, c| classed(seq, Kind::Assign, Some(c));
        let sb = |seq, c| classed(seq, Kind::Sendback, c);
        let tc = |rec: Option<TaskClass>, notes: &[(u64, u64, Note)]| {
            task_class((rec, None), notes, None).0
        };
        assert_eq!(tc(None, &[a(1, Simple)]), Some(Simple));
        assert_eq!(tc(Some(Standard), &[sb(5, None)]), Some(Standard), "kept");
        assert_eq!(tc(None, &[sb(5, None)]), None, "an unclassed task stays so");
        assert_eq!(tc(Some(Simple), &[sb(5, Some(Standard))]), Some(Standard));
        assert_eq!(
            tc(Some(Complex), &[sb(5, Some(Simple))]),
            Some(Complex),
            "never down"
        );
        assert_eq!(tc(None, &[sb(5, Some(Standard))]), Some(Standard));
        assert_eq!(
            tc(Some(Complex), &[a(9, Simple)]),
            Some(Simple),
            "a new assign reclasses"
        );
        // Stream order, whatever order the batch arrived in.
        assert_eq!(
            tc(None, &[sb(7, Some(Complex)), a(3, Simple)]),
            Some(Complex)
        );
        let note = classed(2, Kind::Question, None);
        assert_eq!(tc(Some(Simple), &[note]), Some(Simple));
        // r3's finding 2: the sequence that set it is kept, and older notes change nothing.
        assert_eq!(
            task_class((None, None), &[a(3, Simple)], None),
            (Some(Simple), Some(3))
        );
        let up = (Some(Complex), Some(5));
        assert_eq!(
            task_class(up, &[a(3, Simple)], None),
            up,
            "an older assign again"
        );
        assert_eq!(
            task_class(up, &[a(5, Simple)], None),
            up,
            "the same note again"
        );
        assert_eq!(
            task_class(up, &[a(6, Simple)], None),
            (Some(Simple), Some(6)),
            "a newer one"
        );
        assert_eq!(
            task_class(up, &[sb(8, Some(Simple))], None),
            up,
            "a lower sendback"
        );
        // The sendback that made the tree of a task moved here sets its class.
        let moved = (Some(Complex), Some(5));
        assert_eq!(
            task_class(moved, &[sb(7, Some(Standard))], Some(7)),
            (Some(Standard), Some(7))
        );
        assert_eq!(task_class(moved, &[sb(7, Some(Standard))], None), moved);
        assert_eq!(
            task_class(moved, &[sb(7, None)], Some(7)),
            moved,
            "no class, no change"
        );
        assert_eq!(Simple.up(), Standard);
        assert_eq!(Standard.up(), Complex);
        assert_eq!(Complex.up(), Complex);
    }

    fn review(h: char) -> Option<Create> {
        Some(Create::Review {
            head: h.to_string().repeat(40),
            base: None,
        })
    }

    fn implement(t: &str) -> Option<Create> {
        Some(Create::Implement {
            title: t.into(),
            base: None,
        })
    }

    /// The bot's case (hgl-ai PR 1): an older review naked and delivered again after a
    /// newer one; the newer head is reviewed.
    #[test]
    fn the_latest_review_and_the_first_implement_by_sequence() {
        let head = |c: Option<(u64, Create)>| match c {
            Some((s, Create::Review { head, .. })) => (s, head),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            head(choose_create(vec![(20, review('b')), (10, review('a'))])),
            (20, "b".repeat(40))
        );
        assert_eq!(
            head(choose_create(vec![
                (10, review('a')),
                (20, review('b')),
                (15, None)
            ])),
            (20, "b".repeat(40))
        );
        match choose_create(vec![(20, implement("late")), (10, implement("first"))]) {
            Some((10, Create::Implement { title, .. })) => assert_eq!(title, "first"),
            other => panic!("{other:?}"),
        }
        assert!(choose_create(vec![(1, None)]).is_none());
    }

    #[test]
    fn the_latest_pr_branch_is_prepared_with_all_verdict_heads() {
        let pr = |branch: &str, head: &str| {
            Some(Create::PullRequest {
                branch: branch.into(),
                verdict_heads: vec![head.repeat(40)],
                base: None,
            })
        };
        let Some((
            seq,
            Create::PullRequest {
                branch,
                verdict_heads,
                ..
            },
        )) = choose_create(vec![
            (20, pr("current", "b")),
            (10, pr("earlier", "a")),
            (5, implement("first")),
        ])
        else {
            panic!("expected PR verdict preparation");
        };
        assert_eq!(seq, 5);
        assert_eq!(branch, "current");
        assert_eq!(verdict_heads, ["b".repeat(40), "a".repeat(40)]);
    }
}

pub struct Job {
    pub seat: Arc<SeatRt>,
    pub target: Target,
    /// The tree to create, with the stream sequence of the note asking for it.
    pub create: Option<(u64, Create)>,
    /// (seq, delivery count, note)
    pub notes: Vec<(u64, u64, Note)>,
    pub tick_notes: Vec<(u64, u64, Note)>,
    /// Resolved build summaries for protected build receipts and coordinator recovery notices.
    pub resolved_receipts: std::collections::HashMap<u64, hgl_ai_proto::build::Summary>,
    pub hold: Option<String>,
    pub mode: Option<String>,
    pub binding_idx: usize,
    pub stop: watch::Receiver<Stop>,
    pub slot: TreeSlot,
}

/// How a run ended (seats.md 6, hgl-ai#1023). A clean run publishes no event; the
/// others say how they ended to the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// The runtime exited non-zero, or never started and the last attempt failed.
    Crashed { exit: Option<i32> },
    /// The hard limit of the run stopped it.
    Limit(hgl_ai_proto::EventLimit),
    /// The runtime could not be started this time.
    StartFailed { why: String },
}

impl Ending {
    pub fn event(&self) -> hgl_ai_proto::EventEnding {
        match self {
            Ending::Crashed { exit } => hgl_ai_proto::EventEnding::Crashed { exit: *exit },
            Ending::Limit(limit) => hgl_ai_proto::EventEnding::Limit { limit: *limit },
            Ending::StartFailed { why } => hgl_ai_proto::EventEnding::StartFailed {
                why: hgl_ai_proto::redact::single_line(why, hgl_ai_proto::EVENT_WHY_MAX),
            },
        }
    }

    pub fn text(&self) -> String {
        match self {
            Ending::Crashed { exit: Some(code) } => format!("crashed (exit {code})"),
            Ending::Crashed { exit: None } => "crashed".into(),
            Ending::Limit(limit) => format!("stopped at the {limit}"),
            Ending::StartFailed { why } => format!("could not start: {why}"),
        }
    }
}

/// A failed run (hgl-ai#1023): how it ended, the progress its role knows, the note and
/// task it carried, and the passing cause a written rule may retry. A crash or a stop at
/// a limit is published as a `failed` event at once; only a listed cause is retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The one-line reason, as the log and the turn record give it.
    pub why: String,
    pub ending: Ending,
    /// The passing cause, when the bridge classified one; the rule table decides whether
    /// it is retried.
    pub cause: Option<hgl_ai_config::RetryCause>,
    /// What the role knows of the progress so far.
    pub progress: String,
    /// The note the run handled: (stream sequence, kind, sender).
    pub note: Option<(u64, Kind, Seat)>,
    /// The task, for a run in a task's tree.
    pub task: Option<TaskKey>,
    /// The bridge's id of the turn, for the event's stable id; empty for a turn task that
    /// never got one (it panicked).
    pub turn_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Quota(String),
    /// Boxed: the failure is the size of its report, and a turn's error path should not
    /// carry it in every `Result::Err` of the seat loop.
    Failed(Box<Failure>),
    /// Stopped because its task ended.
    Stopped,
    Shutdown,
    /// The tree cannot be brought to the task's pushed branch without losing work
    /// (hgl-ai#55): the notes are held as for `PrepFailed`, and the controller told once
    /// with a `blocked` note.
    Blocked(String),
    /// Another process holds the turn lock (who, as far as known).
    Busy(String),
    PrepFailed(String),
    /// The agent can never start as given (`proc::Ended::CannotStart`).
    CannotStart(String),
}

#[derive(Debug)]
pub struct TurnOut {
    pub outcome: Outcome,
    pub binding_idx: usize,
}

/// The title naming a new branch of `task` (WORK §2 step 3), trimmed; `None`, with the
/// reason logged, names it from the note's line.
pub(crate) fn new_title(
    lookup: Option<&(dyn IssueTitle + Send + Sync)>,
    task: &TaskKey,
) -> Option<String> {
    let Some(lookup) = lookup else {
        tracing::info!(%task, "hold: naming the new branch from the note");
        return None;
    };
    match lookup.issue_title(&task.repo, task.issue) {
        Ok(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
        Ok(_) => {
            tracing::warn!(%task, "the issue title is empty; naming the new branch from the note");
            None
        }
        Err(why) => {
            tracing::warn!(%task, %why, "issue title unknown; naming the new branch from the note");
            None
        }
    }
}

fn first_line(body: &str) -> String {
    body.lines().next().unwrap_or("").to_string()
}

impl<B: BusApi> Bridge<B> {
    pub(crate) fn plan(&self, seat: &SeatRt, n: &Note) -> Plan {
        let inbox = Plan {
            target: Target::Inbox,
            create: None,
        };
        let Some(task) = n.task() else { return inbox };
        let tree = |review| Target::Tree {
            task: task.clone(),
            review,
        };
        match n.kind {
            Kind::Assign => Plan {
                target: tree(false),
                create: Some(Create::Implement {
                    title: first_line(&n.body),
                    base: n.base.clone(),
                }),
            },
            Kind::Review => match &n.head {
                Some(h) => Plan {
                    target: tree(true),
                    create: Some(Create::Review {
                        head: h.clone(),
                        base: n.base.clone(),
                    }),
                },
                None => inbox,
            },
            Kind::Sendback | Kind::Approved
                if seat.cfg.role == Role::Implementor
                    && let (Some(branch), Some(head)) = (&n.branch, &n.head) =>
            {
                Plan {
                    target: tree(false),
                    create: Some(Create::PullRequest {
                        branch: branch.clone(),
                        verdict_heads: vec![head.clone()],
                        base: n.base.clone(),
                    }),
                }
            }
            _ if self.trees.existing(seat.name(), &task, true).is_some() => Plan {
                target: tree(true),
                create: None,
            },
            _ if self.trees.existing(seat.name(), &task, false).is_some() => Plan {
                target: tree(false),
                create: None,
            },
            // A sendback or approval for a tree this host no longer has (a moved seat):
            // recreate it; the pushed branch is resumed.
            Kind::Sendback | Kind::Approved if seat.cfg.role == Role::Implementor => Plan {
                target: tree(false),
                create: Some(Create::Implement {
                    title: first_line(&n.body),
                    base: n.base.clone(),
                }),
            },
            _ => inbox,
        }
    }

    /// The `HGL_TREES` records, for the task's class (a task moves with its seat, or to
    /// another seat); none when the hub cannot be read.
    async fn tree_records(&self, task: &TaskKey) -> Vec<TreeRecord> {
        self.bus.trees().await.unwrap_or_else(|e| {
            tracing::warn!(%task, "reading HGL_TREES for the task's class: {e}");
            Vec::new()
        })
    }

    pub(crate) async fn turn(self: Arc<Self>, job: Job) -> TurnOut {
        let binding_idx = job.binding_idx;
        let turn_id = self.next_turn_id(job.seat.name());
        let mut draft = Draft::new(
            &self.cfg,
            &job.seat.cfg,
            &job.target,
            &job.notes,
            turn_id.clone(),
        );
        let outcome = self.turn_inner(&job, &turn_id, &mut draft).await;
        // A busy attempt ran no turn: the bridge retries it, and it is not a record.
        if draft.capture && !matches!(outcome, Outcome::Busy(_)) {
            draft.finish(&outcome);
            if let Err(e) = self.bus.turn_put(&draft.record).await {
                tracing::warn!(seat = %job.seat.name(), turn = %turn_id, "publishing the turn record: {e}");
            }
        }
        // The controller carried these failed events; only a clean turn has answered
        // them, so a failed one leaves them for the next batch (hgl-ai#1023).
        if matches!(outcome, Outcome::Clean)
            && let Some((seq, at)) = draft.failed_cursor.take()
        {
            let key = crate::failure::cursor_key(job.seat.name());
            let value = crate::failure::cursor_json(seq, at);
            if let Err(e) = self.bus.state_put(&key, &value).await {
                tracing::warn!(seat = %job.seat.name(), "recording the failed-event cursor: {e}; the events wait for the next batch");
            }
        }
        TurnOut {
            outcome,
            binding_idx,
        }
    }

    async fn turn_inner(&self, job: &Job, turn_id: &str, draft: &mut Draft) -> Outcome {
        let seat = &job.seat;
        let name = seat.name().clone();
        let pr_verdict = matches!(job.create, Some((_, Create::PullRequest { .. })));
        let mut pushed_pr_head = None;
        // The directory, its tree, and its turn lock.
        let (dir, held, file, start) = match &job.target {
            Target::Inbox => {
                let trees = self.trees.clone();
                let n = name.clone();
                let dir = match tokio::task::spawn_blocking(move || trees.ensure_inbox(&n)).await {
                    Ok(Ok(d)) => d,
                    Ok(Err(e)) => return Outcome::PrepFailed(e.to_string()),
                    Err(e) => return Outcome::PrepFailed(e.to_string()),
                };
                match take_lock(&dir).await {
                    Ok(l) => (dir, l, None, None),
                    Err(o) => return o,
                }
            }
            Target::Tree { task, review } => {
                let dir = match self.trees.layout().task_dir(&name, task, *review) {
                    Ok(d) => d,
                    Err(e) => return Outcome::PrepFailed(e.to_string()),
                };
                let mut held = None;
                if dir.exists() {
                    match take_lock(&dir).await {
                        Ok(l) => held = Some(l),
                        Err(o) => return o,
                    }
                }
                if *review
                    && matches!(job.create, Some((_, Create::Review { .. })))
                    && dir.join(TASK_FILE).exists()
                {
                    // Each review starts from a fresh tree and session.
                    let trees = self.trees.clone();
                    let (s, t) = (name.clone(), task.clone());
                    match tokio::task::spawn_blocking(move || trees.remove(&s, &t, true)).await {
                        Ok(Ok(Some(rm))) => {
                            let _reg = self.registry_lock(&rm.key).await;
                            let _ = self.bus.tree_del(&rm.key).await;
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            return Outcome::PrepFailed(format!(
                                "removing the previous review tree: {e}"
                            ));
                        }
                        Err(e) => return Outcome::PrepFailed(e.to_string()),
                    }
                }
                // A tree made anew may continue a task begun on another host or seat: its
                // class is in that tree's record (PROTO-21). With the note that made it.
                let mut start: Option<(Classed, Option<u64>)> = None;
                let mut made = false;
                let mut file = match &job.create {
                    Some((seq, c)) => {
                        let trees = self.trees.clone();
                        let (s, t, c, seq) = (name.clone(), task.clone(), c.clone(), *seq);
                        // No GitHub call during a hold (ROLE-19).
                        let lookup = job.hold.is_none().then(|| self.deps.title.clone());
                        match tokio::task::spawn_blocking(move || {
                            let c = if let (Create::Implement { base, .. }, Some(lookup)) = (&c, lookup.as_ref()) {
                                match lookup.task_pr(&t.repo, t.issue).map_err(|e| hgl_ai_tree::TreeError::Invalid(task_pr_error(&e)))? {
                                    Some((branch, head)) => Create::PullRequest { branch, verdict_heads: vec![head], base: base.clone() },
                                    None => c,
                                }
                            } else { c };
                            trees.create_for_checked(&s, &t, &c, seq, &|| new_title(lookup.as_deref(), &t), &|branch| {
                                let lookup = lookup.as_ref().ok_or_else(|| hgl_ai_tree::TreeError::Invalid("cannot check merged branches during a hold".into()))?;
                                lookup.branch_merged(&t.repo, branch)
                                    .map(|merged| !merged)
                                    .map_err(|_| hgl_ai_tree::TreeError::Invalid("could not check whether the branch has a merged PR".into()))
                            })
                        })
                        .await
                        {
                            Ok(Ok(created)) => {
                                pushed_pr_head = created.pushed_pr_head;
                                made = !created.reused;
                                // Read before this tree's own record replaces the old one.
                                if made && !*review && created.file.class.is_none() {
                                    let recs = self.tree_records(task).await;
                                    start = Some((newest_class(&recs, task), Some(seq)));
                                }
                                if !created.reused
                                    && let Err(e) = self.bus.tree_put(&created.record).await
                                {
                                    tracing::warn!(key = %created.record.key(), "registering: {e}");
                                }
                                created.file
                            }
                            Ok(Err(hgl_ai_tree::TreeError::BranchBlocked(why))) => {
                                return Outcome::Blocked(why);
                            }
                            Ok(Err(e)) => return Outcome::PrepFailed(e.to_string()),
                            Err(e) => return Outcome::PrepFailed(e.to_string()),
                        }
                    }
                    None => match hgl_ai_tree::read_task(&dir) {
                        Ok(f) => f,
                        Err(e) => return Outcome::PrepFailed(e.to_string()),
                    },
                };
                // The tree may be new (or recreated): hold the lock of the file now there.
                let held = match held.filter(|l| same_file(l, &dir.join(lock::TURN_LOCK))) {
                    Some(l) => l,
                    None => match take_lock(&dir).await {
                        Ok(l) => l,
                        Err(o) => return o,
                    },
                };
                // A kept implementor tree a newer handoff reaches (hgl-ai#55): the task may
                // have been elsewhere since its last, so its class follows the newest
                // record, and its branch the commits pushed there.
                // A tree whose first turn never finished has no handoff yet: the note that
                // made it is one of these.
                let newer: Vec<u64> = if made || *review {
                    Vec::new()
                } else {
                    handoffs(&job.notes)
                        .filter(|n| file.handoff_seq.is_none_or(|h| *n > h))
                        .collect()
                };
                if !newer.is_empty() {
                    let recs = self.tree_records(task).await;
                    let own = hgl_ai_proto::tree_key(self.trees.host(), &name, task, false);
                    start = Some(reused_start(
                        (file.class, file.class_seq),
                        file.handoff_seq,
                        &own,
                        &recs,
                        task,
                        &newer,
                    ));
                }
                // Before every turn of an implementor tree, new or kept (TREE-START, hgl-ai#89):
                // never one on a stale tree. One whose HEAD is off its own branch, or that
                // cannot be brought to the pushed branch, holds its notes and tells the
                // controller.
                if !*review && !pr_verdict {
                    // A different checkout needs an open task PR and an exact origin head.
                    if job.hold.is_none()
                        && let Ok(Some(branch)) = self.trees.adoption_candidate(&dir, &file)
                    {
                        let lookup = self.deps.title.clone();
                        let repo = task.repo.clone();
                        let candidate = branch.clone();
                        let task_issue = task.issue;
                        let prs = named_prs(&job.notes, &repo);
                        let registered = file.branch.clone();
                        let proof = tokio::task::spawn_blocking(move || {
                            adoption_proof(
                                lookup.as_ref(),
                                &repo,
                                task_issue,
                                &candidate,
                                &prs,
                                registered.as_deref(),
                            )
                        })
                        .await;
                        if let Ok(Some(proof)) = proof {
                            let key = self.trees.record(&dir, &file, 0).key();
                            let size_dir = dir.clone();
                            let size = tokio::task::spawn_blocking(move || {
                                hgl_ai_tree::dir_size(&size_dir)
                            })
                            .await
                            .unwrap_or(0);
                            let _local = self.registry_lock(&key).await;
                            let _shared =
                                match FileLock::registry(self.trees.layout().root(), &key).await {
                                    Ok(lock) => lock,
                                    Err(_) => {
                                        return Outcome::PrepFailed(
                                            "locking the tree record failed".into(),
                                        );
                                    }
                                };
                            let (trees, d, mut f, b) =
                                (self.trees.clone(), dir.clone(), file.clone(), branch);
                            match tokio::task::spawn_blocking(move || {
                                match proof {
                                    Adoption::Pr(head) => trees.adopt_branch(&d, &mut f, &b, &head),
                                    Adoption::Merged => trees.follow_branch(&d, &mut f, &b),
                                }
                                .map(|adopted| (adopted, f))
                            })
                            .await
                            {
                                Ok(Ok((true, updated))) => {
                                    file = updated;
                                    let rec = self.trees.record(&dir, &file, size);
                                    if self.bus.tree_put(&rec).await.is_err() {
                                        return Outcome::PrepFailed(
                                            "registering the adopted branch failed".into(),
                                        );
                                    }
                                }
                                Ok(Ok((false, _))) => {}
                                _ => {
                                    return Outcome::PrepFailed(
                                        "could not verify the pushed PR branch".into(),
                                    );
                                }
                            }
                        }
                    }
                    let (trees, d, f) = (self.trees.clone(), dir.clone(), file.clone());
                    match tokio::task::spawn_blocking(move || trees.refresh_branch(&d, &f)).await {
                        Ok(Ok(Refresh::Current)) => {}
                        Ok(Ok(Refresh::Forwarded(head))) => {
                            tracing::info!(seat = %name, %task, %head, "fast-forwarded to the pushed branch");
                        }
                        Ok(Ok(Refresh::Blocked {
                            why,
                            files,
                            omitted_files,
                        })) => {
                            let mut paths = files.join(", ");
                            if omitted_files > 0 {
                                paths.push_str(&format!(", and {omitted_files} more"));
                            }
                            let mut message = format!(
                                "{} cannot be brought to its pushed branch: {why}",
                                dir.to_string_lossy().escape_debug()
                            );
                            if !paths.is_empty() {
                                message.push_str(&format!(" ({paths})"));
                            }
                            return Outcome::Blocked(message);
                        }
                        Ok(Err(e)) => {
                            return Outcome::PrepFailed(format!(
                                "refreshing the branch: {}",
                                single_line(&e.to_string(), 512)
                            ));
                        }
                        Err(e) => return Outcome::PrepFailed(single_line(&e.to_string(), 512)),
                    }
                }
                (dir, held, Some(file), start)
            }
        };
        // The turn's directory, for the audit file and the record's `$TASK` redaction.
        draft.set_task_dir(&dir);
        match *job.stop.borrow() {
            Stop::Now => return Outcome::Stopped,
            Stop::Graceful(_) => return Outcome::Shutdown,
            Stop::None => {}
        }
        // The task's class (docs/roles.md §3), recorded in its tree; an inbox turn has none.
        let mut file = file;
        let (class, class_seq) = match (file.as_ref(), start) {
            (Some(_), Some((from, made_by))) => task_class(from, &job.notes, made_by),
            (Some(f), None) => task_class((f.class, f.class_seq), &job.notes, None),
            (None, _) => (None, None),
        };
        // The class picks the seat, not the model (PROTO-21): the seat's binding runs it.
        let binding = seat.binding_at(job.binding_idx);
        let r = match self.cfg.resolve(&binding) {
            Ok(r) => r,
            Err(e) => return Outcome::PrepFailed(format!("seat binding: {e}")),
        };
        draft.set_binding(&r);
        let (cwd, mut writable) = match &job.target {
            Target::Inbox => (dir.clone(), vec![dir.clone()]),
            Target::Tree { task, .. } => {
                let mut w = vec![dir.clone()];
                if let Ok(c) = self.trees.layout().clone_dir(&task.repo) {
                    w.push(c);
                }
                (dir.join("src"), w)
            }
        };
        if self.cfg.builder.worktree {
            match self
                .cfg
                .work_root()
                .map_err(|e| e.to_string())
                .and_then(|root| {
                    hgl_ai_tree::layout::ensure_snapshot_root(&root).map_err(|e| e.to_string())
                }) {
                Ok(root) => writable.push(root),
                Err(e) => {
                    return Outcome::PrepFailed(format!(
                        "provisioning the worktree snapshot root: {e}"
                    ));
                }
            }
        }
        let mut provider_file = None;
        let mut login_dir = None;
        let mut oauth_token = None;
        let provider_env = if let Some(profile) = r.profile.as_ref().map(|p| &self.cfg.profile[p]) {
            if let Some(token_file) = &profile.oauth_token_file {
                let path = match hgl_ai_config::expand(token_file) {
                    Ok(path) => path,
                    Err(_) => return Outcome::PrepFailed("invalid OAuth token path".into()),
                };
                match hgl_ai_config::provider::load_oauth_token(&path, &writable) {
                    Ok(token) => oauth_token = Some(token),
                    Err(e) => return Outcome::PrepFailed(format!("profile: {e}")),
                }
                None
            } else if let Some(env_file) = &profile.env_file {
                let path = match hgl_ai_config::expand(env_file) {
                    Ok(path) => path,
                    Err(_) => return Outcome::PrepFailed("invalid provider env path".into()),
                };
                provider_file = Some(path.clone());
                match hgl_ai_config::provider::load(&path, &writable) {
                    Ok(env) => Some(env),
                    Err(e) => return Outcome::PrepFailed(format!("provider: {e}")),
                }
            } else {
                let name = r.profile.as_deref().expect("profile selected");
                match crate::seatbelt::checked_login_dir(&self.cfg, name) {
                    Ok(dir) => login_dir = Some(dir),
                    Err(e) => return Outcome::PrepFailed(format!("profile: {e}")),
                }
                None
            }
        } else {
            None
        };
        if let Some(selected) = provider_env
            .as_ref()
            .map(|p| PathBuf::from(p.config_dir()))
            .or_else(|| login_dir.clone())
        {
            let selected = match selected.canonicalize() {
                Ok(path) => path,
                Err(_) => return Outcome::PrepFailed("invalid profile directory".into()),
            };
            let dirs = crate::seatbelt::profile_dirs(&self.cfg);
            if dirs.iter().any(|(name, dir)| {
                Some(name) != r.profile.as_ref()
                    && (dir.starts_with(&selected) || selected.starts_with(dir))
            }) {
                return Outcome::PrepFailed("profile directories must be separate".into());
            }
        }
        let login_credentials = login_dir
            .as_deref()
            .map(|d| self.opts.usage_sources.credentials.claude_login(d));
        let mut added_author = false;
        if let Some(f) = file.as_mut() {
            let implementor = !matches!(job.target, Target::Tree { review: true, .. });
            added_author = implementor && !f.families.contains(&r.family);
            if added_author {
                f.families.push(r.family);
            }
            // The newest handoff this tree ran, even one reusing it after another seat's
            // tree was made: verdicts go to that tree's seat (PROTO-21).
            let handoff = implementor
                .then(|| newest_handoff(&job.notes))
                .flatten()
                .filter(|n| f.handoff_seq.is_none_or(|h| *n > h));
            if let Some(n) = handoff {
                f.handoff_seq = Some(n);
            }
            let reclassed = (f.class, f.class_seq) != (class, class_seq);
            if reclassed {
                tracing::info!(seat = %name, target = %job.target, from = ?f.class, to = ?class, ?class_seq, "task class");
                f.class = class;
                f.class_seq = class_seq;
            }
            if (added_author || reclassed || handoff.is_some())
                && let Err(e) = hgl_ai_tree::write_task(&dir, f)
            {
                return Outcome::PrepFailed(format!("recording the family and class: {e}"));
            }
            // Publish on every attempt: a previous attempt may have saved task.json but
            // failed to publish it, and the gate must see the author before the turn.
            let d = dir.clone();
            let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&d))
                .await
                .unwrap_or(0);
            let rec = self.trees.record(&dir, f, size);
            // A report may have read the legacy branch just before this reconciliation.
            // Publish behind that report, so it cannot restore the old branch.
            let _registry = if pr_verdict {
                let key = rec.key();
                let local = self.registry_lock(&key).await;
                match FileLock::registry(self.trees.layout().root(), &key).await {
                    Ok(shared) => Some((local, shared)),
                    Err(e) => {
                        return Outcome::PrepFailed(format!("locking the PR tree record: {e}"));
                    }
                }
            } else {
                None
            };
            if let Err(e) = self.bus.tree_put(&rec).await {
                return Outcome::PrepFailed(format!(
                    "registering the task's families and class: {e}"
                ));
            }
        }
        let session_key = r
            .profile
            .as_ref()
            .map_or_else(|| r.runtime.to_string(), |p| format!("{}@{p}", r.runtime));
        let resume = file
            .as_ref()
            .and_then(|f| f.sessions.get(&session_key))
            .cloned();
        // An implementor tree whose branch the bridge commits (PROTO-28): the turn stamp is
        // recorded first, and what the last step held opens the prompt.
        let work = match (&job.target, file.as_ref()) {
            (Target::Tree { review: false, .. }, Some(_))
                if self.cfg.bridge.work.bridge_commits() =>
            {
                let stamp = hgl_ai_tree::work::Stamp {
                    seat: name.to_string(),
                    family: r.family.to_string(),
                    model: r.model.clone(),
                };
                let (trees, d) = (self.trees.clone(), dir.clone());
                match tokio::task::spawn_blocking(move || trees.work_begin(&d, stamp)).await {
                    Ok(Ok(rec)) => Some(rec),
                    Ok(Err(e)) => {
                        return Outcome::PrepFailed(format!(
                            "recording the turn stamp: {}",
                            single_line(&e.to_string(), 512)
                        ));
                    }
                    Err(e) => return Outcome::PrepFailed(single_line(&e.to_string(), 512)),
                }
            }
            _ => None,
        };
        let tick_items: Vec<_> = job.tick_notes.iter().map(|(s, d, n)| (*s, *d, n)).collect();
        let items: Vec<prompt::Item> = job.notes.iter().map(|(s, d, n)| (*s, *d, n)).collect();
        let controller = self.cfg.controller().ok();
        let author_checklist = if seat.cfg.role == Role::Implementor {
            prompt::load_author_checklist(
                &self.bus,
                &name,
                &self.cfg.github.owner,
                file.as_ref().map(|f| f.repo.as_str()),
            )
            .await
        } else {
            None
        };
        // The hub's versioned runbook and fleet policy, or the built-in fallback (OWN-7).
        let runbook = if seat.cfg.role == Role::Controller {
            Some(prompt::load_controller_runbook(&self.bus, &name, &self.cfg).await)
        } else {
            None
        };
        if let Some(runbook) = &runbook {
            // The revision the prompt was built under; a later publish never relabels it.
            draft.set_runbook(runbook.revision);
        }
        // A controller's batch carries the failed runs since its last clean turn
        // (hgl-ai#1023); the cursor moves only once this turn completes cleanly.
        let failed_events = if seat.cfg.role == Role::Controller {
            self.controller_failed_events(&name).await
        } else {
            Vec::new()
        };
        if let Some((seq, at, _)) = failed_events.last() {
            draft.failed_cursor = Some((*seq, *at));
        }
        let text = prompt::build(
            &prompt::Context {
                deferred: &tick_items,
                host: &self.cfg.host,
                seat: &name,
                controller: controller.as_ref(),
                role: seat.cfg.role,
                runtime: r.runtime,
                family: r.family,
                model: &r.model,
                class,
                task: file.as_ref(),
                pushed_pr_head: pushed_pr_head.as_deref(),
                hold: job.hold.as_deref(),
                mode: job.mode.as_deref(),
                author_checklist: author_checklist.as_deref(),
                work: work.as_ref().map(|w| prompt::Work {
                    held: w.held.as_deref(),
                }),
                controller_runbook: runbook.as_ref().map(|r| r.text.as_str()),
                status_post_secs: runbook.as_ref().and_then(|r| r.status_post_secs),
                failed_events: &failed_events,
                controller_failed_max: self.opts.controller_failed_max,
                resolved_receipts: &job.resolved_receipts,
            },
            &items,
        );
        let program = self
            .opts
            .bins
            .get(&r.runtime)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(r.runtime.as_str()));
        let input = TurnInput {
            prompt: &text,
            resolved: &r,
            resume: resume.as_deref(),
            cwd: &cwd,
            writable: &writable,
            capture: draft.capture,
        };
        let mut spec = adapter::command_with_policy(&program, &input, cfg!(target_os = "macos"));
        if let Some(dir) = &login_dir {
            spec.env.push(("CLAUDE_CONFIG_DIR".into(), dir.into()));
        }
        if let Some(env) = &provider_env {
            spec.env
                .extend(env.entries().map(|(k, v)| (k.into(), v.into())));
        }
        if let Some(token) = &oauth_token {
            spec.env.push((
                hgl_ai_config::provider::OauthToken::ENV.into(),
                token.value().into(),
            ));
        }

        let env: [(&str, OsString); 5] = [
            ("TMPDIR", dir.join("tmp").into()),
            ("CARGO_TARGET_DIR", dir.join("build").into()),
            ("HGL_AI_TASK_DIR", dir.clone().into()),
            ("HGL_AI_SEAT", name.as_str().into()),
            ("HGL_AI_ROLE", seat.cfg.role.as_str().into()),
        ];
        spec.env.extend(env.into_iter().map(|(k, v)| (k.into(), v)));
        // The bridge's PID namespace: a commit step the turn runs checks it runs there
        // (PROTO-28).
        if let Some(ns) = hgl_ai_tree::work::own_pid_ns() {
            spec.env
                .push((hgl_ai_tree::work::PIDNS_ENV.into(), ns.into()));
        }
        if let Some(revision) = runbook.as_ref().map(|r| r.revision) {
            // The revision this turn runs under, for its turn record (hgl-ai#728).
            spec.env.push((
                "HGL_AI_RUNBOOK_REVISION".into(),
                revision.to_string().into(),
            ));
        }
        // The turn's private note send endpoint (hgl-ai#475): `hgl-ai note send` inside the
        // turn submits a draft here, and the bridge stamps the headers it knows.
        let endpoint = match crate::note_send::Endpoint::bind().await {
            Ok(endpoint) => endpoint,
            Err(e) => return Outcome::PrepFailed(format!("the note send endpoint: {e}")),
        };
        let controller_seat = match self.cfg.controller() {
            Ok(controller) => controller,
            Err(e) => return Outcome::PrepFailed(format!("github.controller: {e}")),
        };
        let turn_send = crate::note_send::TurnContext {
            seat: name.clone(),
            task: file.clone(),
            checkout: cwd.clone(),
            git: self.trees.git().clone(),
            family: r.family.to_string(),
            model: r.model.clone(),
            runtime: r.runtime.as_str().to_string(),
            controller: controller_seat,
            triage: seat.cfg.role == Role::Triage,
        };
        spec.env.push((
            crate::note_send::ENDPOINT_ENV.into(),
            endpoint.address().into(),
        ));
        spec.env
            .push((crate::note_send::TOKEN_ENV.into(), endpoint.token().into()));
        let mem_gb = seat.cfg.memcap_gb.unwrap_or(self.cfg.limits.memcap_gb);
        let stem = format!("{}-{}", hgl_ai_proto::utc_now_stamp(), session_key);
        let (out_log, err_log) = open_logs(&dir.join("log"), &stem, self.opts.keep_logs);
        if let Err(e) = record_prompt(&dir.join("prompts"), &stem, &text, self.opts.keep_logs) {
            tracing::warn!(dir = %dir.display(), "recording the prompt: {e}");
        }
        tracing::info!(seat = %name, target = %job.target, runtime = %r.runtime, model = %r.model, resume = resume.is_some(), "turn starting");
        let mut parser = Parser::new(r.runtime);
        let mut capture = Capture::new(r.runtime, draft.capture);
        let limits = Limits {
            mem_bytes: mem_gb.saturating_mul(1 << 30),
            timeout: self.opts.turn_timeout,
            kill_grace: self.opts.kill_grace,
            max_line: self.opts.max_line,
            method: self.opts.cap_method,
        };
        // The turn id is the marker of the turn's processes (`HGL_AI_TURN`) and the id of
        // its record; the CLI audit uses the marker's presence.
        let marker = turn_id.to_string();
        // A previous turn's audit lines must never be read as this turn's actions.
        record::reset_audit(&dir);
        let before = if added_author { clean_head(&cwd) } else { None };
        // Running from here: the task is valid, its tree ready and its lock ours (hgl-ai#173).
        let _running = crate::TurnMark::new(
            &job.seat,
            &job.target,
            job.notes.iter().map(|n| n.0).max(),
            draft.runbook.clone(),
            &self.beat_now,
        );
        if self.cfg.power.can_sleep
            && !self
                .power_event(hgl_ai_bus::power::PowerEvent::Heartbeat)
                .await
                .is_ok_and(|p| p.awake())
        {
            return Outcome::Busy("waiting for an awake claim".into());
        }
        let sandbox = match crate::seatbelt::seat(
            &self.cfg,
            &self.opts,
            r.runtime,
            &dir,
            &writable,
            false,
            provider_env
                .as_ref()
                .map(|p| Path::new(p.config_dir()))
                .or(login_dir.as_deref()),
            provider_file.as_deref(),
        ) {
            Ok(sandbox) => sandbox,
            Err(e) => {
                // A missing agent cannot acquire a program grant. Keep the same
                // terminal outcome as a direct spawn instead of retrying setup.
                return match proc::missing_program(&spec) {
                    Some(why) => Outcome::CannotStart(why),
                    None => Outcome::PrepFailed(format!("Seatbelt seat: {e}")),
                };
            }
        };
        // The agent and its note send endpoint run together; the block ends both before the
        // turn reads the parser and releases its checkout lock.
        let run = {
            let masker = proc::Masker::default();
            let run = proc::run_agent(
                r.runtime,
                match &provider_env {
                    Some(env) => proc::Auth::Provider(env),
                    None => match (&login_credentials, &oauth_token) {
                        (Some(credentials), _) => proc::Auth::Login(credentials),
                        (None, Some(token)) => proc::Auth::Token(token),
                        (None, None) => proc::Auth::Native(&self.opts.usage_sources.credentials),
                    },
                },
                &spec,
                &masker,
                proc::AgentLaunch::Seat(sandbox.as_ref()),
                limits,
                job.stop.clone(),
                Some(&held),
                &marker,
                Some(&job.slot),
                |l| {
                    parser.line(l);
                    capture.line(l);
                },
                out_log,
                err_log,
            );
            tokio::pin!(run);
            let (send_stop, send_stopped) = watch::channel(false);
            let handler = crate::note_send::TurnHandler {
                context: &turn_send,
                bus: &self.bus,
            };
            let serve = endpoint.serve(send_stopped, &handler);
            tokio::pin!(serve);
            let mut serving = true;
            let run = loop {
                tokio::select! {
                    run = &mut run => break run,
                    () = &mut serve, if serving => {
                        serving = false;
                        tracing::warn!(seat = %name, "the note send endpoint stopped; later sends in this turn fail");
                    }
                }
            };
            let _ = send_stop.send(true);
            if serving {
                // Let exchanges already in flight answer before the port closes.
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut serve).await;
            }
            run
        };
        drop(endpoint);
        draft.set_captured(capture.finish());
        draft.add_audit(record::read_audit(&dir));
        if seat.cfg.headless && !matches!(run.ended, Ended::CannotStart(_) | Ended::SpawnFailed(_))
        {
            // One event per launch, even for coalesced wakes. A console tick takes
            // precedence; otherwise the oldest waking note names the trigger.
            if let Some((seq, _, trigger)) = job
                .notes
                .iter()
                .find(|(_, _, n)| n.kind == Kind::Tick && n.sender == Seat::console())
                .or_else(|| job.notes.first())
                && let Err(e) = self.bus.screen_turn(trigger.kind, *seq).await
            {
                tracing::warn!(seq, "recording controller turn trigger: {e}");
            }
        }
        if run.long_lines > 0 {
            tracing::warn!(seat = %name, lines = run.long_lines, "over-long output lines were skipped");
        }
        let exited_ok = run.ended.success();
        let parsed = parser.finish(exited_ok, &run.stderr_tail);
        // Only remove a newly recorded author when the stream and checkout both prove
        // that this refusal did no work. Unknown state retains the author.
        let mut rollback_error = None;
        if added_author
            && matches!(run.ended, Ended::Exited(_))
            && parsed.quota
            && !parsed.activity
            && run.long_lines == 0
            && before.is_some()
            && before == clean_head(&cwd)
            && let Some(f) = file.as_mut()
        {
            let rec = self.trees.record(&dir, f, 0);
            let _reg = self.registry_lock(&rec.key()).await;
            f.families.retain(|family| *family != r.family);
            if let Err(e) = hgl_ai_tree::write_task(&dir, f) {
                rollback_error = Some(format!("rolling back the family: {e}"));
            } else {
                let d = dir.clone();
                let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&d))
                    .await
                    .unwrap_or(0);
                let rec = self.trees.record(&dir, f, size);
                if let Err(e) = self.bus.tree_put(&rec).await {
                    rollback_error = Some(format!("registering the family rollback: {e}"));
                    // Restore the conservative local record if publication failed.
                    f.families.push(r.family);
                    if let Err(e) = hgl_ai_tree::write_task(&dir, f) {
                        tracing::error!("restoring the family after failed rollback: {e}");
                    }
                }
            }
        }
        // Only a verified task PR may replace the recorded branch. The common case
        // does not acquire registry locks, so a report cannot delay a finished turn.
        if run.reaped
            && job.hold.is_none()
            && let (
                Some(f),
                Target::Tree {
                    task,
                    review: false,
                },
            ) = (file.as_mut(), &job.target)
            && let Ok(Some(branch)) = self.trees.adoption_candidate(&dir, f)
        {
            let lookup = self.deps.title.clone();
            let repo = task.repo.clone();
            let candidate = branch.clone();
            let task_issue = task.issue;
            let prs = named_prs(&job.notes, &repo);
            let registered = f.branch.clone();
            let proof = tokio::task::spawn_blocking(move || {
                adoption_proof(
                    lookup.as_ref(),
                    &repo,
                    task_issue,
                    &candidate,
                    &prs,
                    registered.as_deref(),
                )
            })
            .await;
            if let Ok(Some(proof)) = proof {
                let key = self.trees.record(&dir, f, 0).key();
                let size_dir = dir.clone();
                let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&size_dir))
                    .await
                    .unwrap_or(0);
                let _local = self.registry_lock(&key).await;
                if let Ok(_shared) = FileLock::registry(self.trees.layout().root(), &key).await {
                    let (trees, d, mut updated) = (self.trees.clone(), dir.clone(), f.clone());
                    if let Ok(Ok((true, adopted))) = tokio::task::spawn_blocking(move || {
                        match proof {
                            Adoption::Pr(head) => {
                                trees.adopt_branch(&d, &mut updated, &branch, &head)
                            }
                            Adoption::Merged => trees.follow_branch(&d, &mut updated, &branch),
                        }
                        .map(|adopted| (adopted, updated))
                    })
                    .await
                    {
                        *f = adopted;
                        let rec = self.trees.record(&dir, f, size);
                        if let Err(e) = self.bus.tree_put(&rec).await {
                            tracing::warn!("registering the adopted branch: {e}");
                        }
                    }
                }
            }
        }
        // Turn end (PROTO-28): what the turn left is committed and pushed, under the turn
        // lock still held. Not for a turn stopped by an ending note or a shutdown, nor while
        // a process of the turn may still write to the tree.
        if work.is_some()
            && run.reaped
            && matches!(
                run.ended,
                Ended::Exited(_) | Ended::TimedOut | Ended::MemoryCap
            )
            && let Some(f) = file.as_ref()
        {
            self.work_turn_end(&name, &dir, f).await;
        }
        if let (Some(id), Target::Tree { .. }) = (&parsed.session_id, &job.target)
            && let Err(e) = save_session(&dir, &session_key, id)
        {
            tracing::warn!(dir = %dir.display(), "saving the session id: {e}");
        }
        if !run.reaped {
            tracing::error!(seat = %name, "a process of the turn survived; the turn lock stays held by it");
        }
        drop(held);
        let quota =
            matches!(run.ended, Ended::Exited(_)) && parsed.quota && !parsed.success(exited_ok);
        if !matches!(
            run.ended,
            Ended::CannotStart(_) | Ended::SpawnFailed(_) | Ended::ShutdownKilled
        ) {
            let refusal = quota.then(|| crate::usage::RefusedTurn {
                profile: r.profile.clone(),
                seat: name.clone(),
                family: r.family,
                model: r.model.clone(),
                at: hgl_ai_proto::utc_now_stamp(),
                id: marker.clone(),
            });
            if provider_env.is_none()
                && ((login_dir.is_none() && oauth_token.is_none()) || refusal.is_some())
            {
                seat.usage[&r.runtime].after_turn(r.runtime, refusal);
            }
        }
        if let Some(provider) = &r.profile
            && provider_env.is_some()
            && !matches!(
                run.ended,
                Ended::CannotStart(_) | Ended::SpawnFailed(_) | Ended::ShutdownKilled
            )
        {
            let event = hgl_ai_proto::ProviderTurnUsage {
                runtime: r.runtime,
                account: hgl_ai_proto::account_fingerprint(&format!(
                    "provider:{}:{}",
                    self.cfg.host, provider
                )),
                host: self.cfg.host.clone(),
                seat: name.clone(),
                provider: provider.clone(),
                family: r.family,
                model: r.model.clone(),
                at: hgl_ai_proto::utc_now_stamp(),
                input_tokens: parsed.input_tokens,
                output_tokens: parsed.output_tokens,
            };
            if let Err(e) = self.bus.provider_turn(&event, &marker).await {
                tracing::warn!(seat = %name, "publishing provider usage: {e}");
            }
        }
        let err = parsed.error.clone().unwrap_or_default();
        let progress = failure_progress(draft, file.as_ref(), &run);
        let note = job
            .notes
            .iter()
            .min_by_key(|(seq, _, _)| *seq)
            .map(|(seq, _, n)| (*seq, n.kind, n.sender.clone()));
        let task = match &job.target {
            Target::Tree { task, .. } => Some(task.clone()),
            Target::Inbox => None,
        };
        let network = (!parsed.success(exited_ok) && parsed.network).then_some(RetryCause::Network);
        let fail = |why: String, ending: Ending, cause: Option<RetryCause>| {
            Outcome::Failed(Box::new(Failure {
                why,
                ending,
                cause,
                progress: progress.clone(),
                note: note.clone(),
                task: task.clone(),
                turn_id: turn_id.to_string(),
            }))
        };
        match run.ended {
            Ended::Stopped => Outcome::Stopped,
            Ended::ShutdownKilled => Outcome::Shutdown,
            Ended::TimedOut => fail(
                format!("time limit {:?}", self.opts.turn_timeout),
                Ending::Limit(hgl_ai_proto::EventLimit::Time),
                None,
            ),
            Ended::MemoryCap => fail(
                format!("memory cap {mem_gb} GiB reached"),
                Ending::Limit(hgl_ai_proto::EventLimit::Memory),
                None,
            ),
            Ended::SpawnFailed(e) => fail(
                e.clone(),
                Ending::StartFailed { why: e },
                Some(RetryCause::Spawn),
            ),
            Ended::CannotStart(e) => Outcome::CannotStart(e),
            Ended::Exited(_) if rollback_error.is_some() => {
                Outcome::PrepFailed(rollback_error.unwrap())
            }
            Ended::Exited(_) if parsed.success(exited_ok) => Outcome::Clean,
            Ended::Exited(code) if quota => {
                // A vendor rate limit is a passing cause when a written rule says so;
                // otherwise the refusal keeps today's fallback path (until hgl-ai#1028).
                let rate_limited =
                    parsed.rate_limit && self.retry_rule(RetryCause::RateLimit).is_some();
                if rate_limited {
                    fail(
                        if err.is_empty() {
                            "rate limit refusal".into()
                        } else {
                            err
                        },
                        Ending::Crashed {
                            exit: (code != 0).then_some(code),
                        },
                        Some(RetryCause::RateLimit),
                    )
                } else {
                    Outcome::Quota(if err.is_empty() {
                        "quota refusal".into()
                    } else {
                        err
                    })
                }
            }
            Ended::Exited(code) if r.runtime == Runtime::Kimi => {
                let why = match code {
                    4 => "Kimi session is in use".into(),
                    0 => "Kimi exited without a successful session result".into(),
                    _ => format!("Kimi turn failed (exit {code})"),
                };
                fail(
                    why,
                    Ending::Crashed {
                        exit: (code != 0).then_some(code),
                    },
                    network,
                )
            }
            Ended::Exited(code) => {
                let tail = run
                    .stderr_tail
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .to_string();
                let message = format!("exit {code}: {err} {tail}");
                let why = if sandbox.is_some() {
                    format!("Seatbelt seat: {}", single_line(message.trim(), 512))
                } else {
                    message.trim().to_string()
                };
                fail(
                    why,
                    Ending::Crashed {
                        exit: (code != 0).then_some(code),
                    },
                    network,
                )
            }
        }
    }

    /// The rule a passing cause is retried by, if the configuration writes one
    /// (hgl-ai#1023, seats.md 6).
    fn retry_rule(&self, cause: RetryCause) -> Option<&hgl_ai_config::RetryRule> {
        self.opts.retry.iter().find(|rule| rule.cause == cause)
    }
}

/// What the role knows of a failed run's progress (roles.md 8): the runtime's closing
/// summary and actions where the seat is captured, the tree's branch, and how long the
/// turn ran. Redacted and bounded like every event text; never model secrets.
fn failure_progress(
    draft: &record::Draft,
    file: Option<&hgl_ai_tree::TaskFile>,
    run: &proc::Run,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(summary) = draft.record.summary.as_deref()
        && !summary.trim().is_empty()
    {
        parts.push(format!("summary: {}", summary.trim()));
    }
    if !draft.record.actions.is_empty() {
        parts.push(format!("{} actions", draft.record.actions.len()));
    }
    if let Some(file) = file {
        let branch = file
            .branch
            .as_deref()
            .map_or_else(|| "detached".to_string(), |b| format!("branch {b}"));
        let head = file
            .head
            .as_deref()
            .or(Some(file.start.as_str()))
            .map(|h| format!(" at {}", h.get(..8).unwrap_or(h)))
            .unwrap_or_default();
        parts.push(format!("{branch}{head}"));
    }
    let tail = run
        .stderr_tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if !tail.trim().is_empty() {
        parts.push(format!("last stderr: {}", tail.trim()));
    }
    let text = if parts.is_empty() {
        "no progress exposed".to_string()
    } else {
        parts.join("; ")
    };
    hgl_ai_proto::turns::sanitize_text(&text, None, 2048)
}

impl<B: BusApi> Bridge<B> {
    /// Commit and push what a turn left; the outcome goes to `work.json` and the log.
    async fn work_turn_end(&self, seat: &Seat, dir: &Path, file: &hgl_ai_tree::TaskFile) {
        let rules = match hgl_ai_tree::work::Rules::new(&self.cfg) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%seat, "turn end: no commit: {e}");
                return;
            }
        };
        let (trees, d, f) = (self.trees.clone(), dir.to_path_buf(), file.clone());
        match tokio::task::spawn_blocking(move || trees.work_turn_end(&d, &f, &rules)).await {
            Ok(Ok(Ok(done))) => {
                if done.commit.is_some() || done.pushed {
                    tracing::info!(%seat, task = %file.task(), head = %done.head, commit = ?done.commit, pushed = done.pushed, "turn end: committed and pushed");
                }
            }
            Ok(Ok(Err(refused))) => {
                tracing::warn!(%seat, task = %file.task(), "turn end: {refused}");
            }
            Ok(Err(e)) => {
                tracing::warn!(%seat, task = %file.task(), "turn end: {}", single_line(&e.to_string(), 512))
            }
            Err(e) => tracing::warn!(%seat, task = %file.task(), "turn end: {e}"),
        }
    }
}

// A dirty or unreadable checkout cannot prove that the turn did no work.
fn clean_head(cwd: &Path) -> Option<Vec<u8>> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let status = git(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignored=matching",
    ])?;
    if !status.is_empty() {
        return None;
    }
    git(&["rev-parse", "HEAD"])
}

/// Take `<dir>/turn.lock`, or the `Busy` outcome when another process holds it.
async fn take_lock(dir: &Path) -> Result<FileLock, Outcome> {
    let p = dir.join(lock::TURN_LOCK);
    match FileLock::turn_patiently(&p).await {
        Ok(Some(l)) => Ok(l),
        Ok(None) => Err(Outcome::Busy(holders(&p))),
        Err(e) => Err(Outcome::PrepFailed(format!("{}: {e}", p.display()))),
    }
}

fn same_file(l: &FileLock, p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).is_ok_and(|m| l.id() == Some((m.dev(), m.ino())))
    }
    #[cfg(not(unix))]
    {
        let _ = (l, p);
        true
    }
}

fn save_session(dir: &Path, runtime: &str, id: &str) -> hgl_ai_tree::Result<()> {
    let mut f = hgl_ai_tree::read_task(dir)?;
    if f.sessions.get(runtime).map(String::as_str) != Some(id) {
        f.sessions.insert(runtime.to_string(), id.to_string());
        hgl_ai_tree::write_task(dir, &f)?;
    }
    Ok(())
}

/// `<dir>/<stem>.out|.err` (`<UTC>-<runtime>`), keeping the newest `keep` turns.
fn open_logs(
    dir: &Path,
    stem: &str,
    keep: usize,
) -> (Option<std::fs::File>, Option<std::fs::File>) {
    if std::fs::create_dir_all(dir).is_err() {
        return (None, None);
    }
    prune(dir, keep.saturating_sub(1) * 2);
    let open = |ext: &str| std::fs::File::create(dir.join(format!("{stem}.{ext}"))).ok();
    (open("out"), open("err"))
}

/// The turn's whole prompt in `<dir>/<stem>.md`, beside its logs; the newest `keep` kept.
fn record_prompt(dir: &Path, stem: &str, prompt: &str, keep: usize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    prune(dir, keep.saturating_sub(1));
    std::fs::write(dir.join(format!("{stem}.md")), prompt)
}

/// Remove the oldest files of `dir` (by name) until `keep` are left.
fn prune(dir: &Path, keep: usize) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        let excess = names.len().saturating_sub(keep);
        for p in names.into_iter().take(excess) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Who holds a turn lock: the live holders where they can be found, else the pid the
/// lock file names (the bridge that started that turn).
fn holders(p: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(m) = std::fs::metadata(p) {
            let pids = proc::members(&TreeId {
                lock: Some((m.dev(), m.ino())),
                lock_path: Some(p.to_path_buf()),
                ..TreeId::default()
            });
            if !pids.is_empty() {
                return format!("pids {pids:?}");
            }
        }
    }
    match lock::holder(p) {
        Some(pid) => format!("the lock file names pid {pid}"),
        None => "unknown".into(),
    }
}

/// Kill whatever still holds a turn lock (a stray of an earlier turn). `true` when none is left.
pub async fn reap_lock_holders(path: &Path, grace: Duration) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(path) else {
            return true;
        };
        let t = TreeId {
            lock: Some((m.dev(), m.ino())),
            lock_path: Some(path.to_path_buf()),
            ..TreeId::default()
        };
        tracing::warn!(lock = %path.display(), holders = ?proc::members(&t), "killing the holders of a turn lock");
        proc::reap(&t, grace, Duration::from_secs(10)).await
    }
    #[cfg(not(unix))]
    {
        let _ = (path, grace);
        true
    }
}
