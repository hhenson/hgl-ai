//! Tasks whose pull request merged outside `gh land` (hgl-ai#538, docs/protocol.md
//! PROTO-25): the coordinator sends the `landed` note `gh land` would have sent, to `all`, so
//! each bridge removes the task's trees (PROTO-14). Fail-safe and narrow: one proof only.
//!
//! - The proof: the pull request recorded for the task's assignment, by repository, number
//!   and head, merged at that head. A pull request is recorded for an assignment when a note
//!   author's standing `Ready` on it names the task at its head and the task's own `ready`
//!   note at that head is on the bus after the assignment's `assign`. A branch name, an
//!   issue's state, a closed pull request or a `Ready` from before the assignment ends
//!   nothing; those stay manual.
//! - The fence: the end carries the assignment's `assign_seq`; a bridge removes only trees
//!   whose assignment is at most that, so a later assignment is never ended. A task with a
//!   tree whose assignment is unknown, or more than one pull request recorded for the
//!   assignment with any of them open or unanswered, is left alone.
//! - One publisher: a pull request with a landing record (`landing.<repo>.<pr>`) or in
//!   `landed.log` is `gh land`'s.
//! - Replay: an end is recorded (`pending`) before it is sent. Before it is sent, or sent
//!   again after a stop, it is dropped if a tree now records a later assignment, and looked
//!   for on the stream by its message id: one found there is recorded with its sequence, not
//!   sent again.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{Kind, Note, Seat, TaskKey, TreeRecord, check_head, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::table::PrInfo;
use crate::{Result, Settings, progress, state};

/// `HGL_STATE` key of the recorded pull requests, the ends sent and those not yet sent.
pub const KEY_ENDED: &str = "coord.ended";
/// Pull requests asked about per query.
const CHUNK: usize = 40;
/// Notes read per page when looking for a task's `ready` note.
const PAGE: usize = 256;

fn task_key(repo: &str, number: u64) -> String {
    format!("{repo}#{number}")
}

/// A pull request recorded for an assignment of a task (the proof's evidence).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Recorded {
    pub pr: u64,
    pub head: String,
    /// The assignment it was recorded for.
    pub assign_seq: u64,
}

/// An end sent: its stamp and the stream sequence it was published at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sent {
    at: String,
    seq: u64,
}

/// `HGL_STATE/coord.ended`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// The pull requests recorded for each task (`repo#number`).
    #[serde(default)]
    recorded: BTreeMap<String, Vec<Recorded>>,
    /// The ends sent, by `repo#number@assign_seq`, while the task's trees remain.
    #[serde(default)]
    sent: BTreeMap<String, Sent>,
    /// Ends recorded and not yet published, sent as recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Note>,
}

fn sent_key(repo: &str, number: u64, assign_seq: Option<u64>) -> String {
    format!(
        "{repo}#{number}@{}",
        assign_seq.map_or("-".into(), |a| a.to_string())
    )
}

/// A task's trees as the registry has them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Trees {
    /// The newest assignment any of them records (`assign_seq`).
    pub assigned: Option<u64>,
    /// The highest effective assignment (`assign_seq`, else `seq`); `None` when a tree has
    /// neither: the fence cannot be set, and the task is left alone.
    pub fence: Option<u64>,
}

/// The tasks of `trees` in configured repositories.
pub(crate) fn tasks(trees: &[TreeRecord], repos: &[String]) -> BTreeMap<TaskKey, Trees> {
    let mut by: BTreeMap<TaskKey, (Option<u64>, Option<u64>, bool)> = BTreeMap::new();
    for t in trees {
        if t.task.issue == 0 || !repos.contains(&t.task.repo) {
            continue;
        }
        let e = by.entry(t.task.clone()).or_default();
        e.0 = e.0.max(t.assign_seq);
        match t.assign_seq.or(t.seq) {
            Some(a) => e.1 = e.1.max(Some(a)),
            None => e.2 = true,
        }
    }
    by.into_iter()
        .map(|(k, (assigned, fence, unknown))| {
            (
                k,
                Trees {
                    assigned,
                    fence: fence.filter(|_| !unknown),
                },
            )
        })
        .collect()
}

/// Whether the task's own `ready` note at `head` is on the bus after `assign_seq`: the
/// standing `Ready` is this assignment's, not one from before it.
async fn ready_after(
    b: &Bus,
    s: &Settings,
    task: &TaskKey,
    head: &str,
    assign_seq: u64,
) -> Result<bool> {
    let mut from = assign_seq + 1;
    loop {
        let (notes, last) = b
            .read_page(std::slice::from_ref(&s.controller), from, PAGE)
            .await?;
        if notes.iter().any(|n| {
            n.seq > assign_seq
                && n.note.kind == Kind::Ready
                && n.note.task().as_ref() == Some(task)
                && n.note
                    .head
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(head))
        }) {
            return Ok(true);
        }
        match last {
            Some(l) => from = l + 1,
            None => return Ok(false),
        }
    }
}

/// Record the pull request each standing `Ready` names for its task's current assignment,
/// when the task's `ready` note at that head followed the assignment. Never moved to a
/// later assignment: a new one needs its own `Ready`.
async fn record_ready(
    b: &Bus,
    s: &Settings,
    rec: &mut Record,
    tasks: &BTreeMap<TaskKey, Trees>,
    infos: &[PrInfo],
) -> Result<()> {
    for i in infos {
        let Some(issue) = i.ready_task else { continue };
        let task = TaskKey {
            repo: i.row.repo.clone(),
            issue,
        };
        let Some(assign_seq) = tasks.get(&task).and_then(|t| t.assigned) else {
            continue;
        };
        let entry = Recorded {
            pr: i.row.number,
            head: i.row.head.clone(),
            assign_seq,
        };
        let key = task_key(&task.repo, issue);
        if rec.recorded.get(&key).is_some_and(|l| l.contains(&entry)) {
            continue;
        }
        if !ready_after(b, s, &task, &entry.head, assign_seq).await? {
            continue;
        }
        let list = rec.recorded.entry(key).or_default();
        // A new head of the same pull request for the same assignment replaces the old.
        list.retain(|r| (r.pr, r.assign_seq) != (entry.pr, entry.assign_seq));
        list.push(entry);
    }
    Ok(())
}

/// The query for the pull requests `prs` (`repo`, number): their state at merge.
pub(crate) fn query(owner: &str, prs: &[(String, u64)]) -> (String, Vec<(String, String)>) {
    let mut decl = String::from("$owner: String!");
    let mut body = String::new();
    let mut vars = vec![("owner".to_string(), owner.to_string())];
    for (i, (repo, pr)) in prs.iter().enumerate() {
        decl.push_str(&format!(", $r{i}: String!"));
        vars.push((format!("r{i}"), repo.clone()));
        body.push_str(&format!(
            "  p{i}: repository(owner: $owner, name: $r{i}) {{ pullRequest(number: {pr}) {{ number state mergedAt headRefOid mergeCommit {{ oid }} }} }}\n"
        ));
    }
    let q = format!("query Ended({decl}) {{\n  rateLimit {{ cost remaining resetAt }}\n{body}}}");
    (q, vars)
}

/// GitHub's answers, by (`repo`, number); none where there was none.
async fn read<G: Gh>(
    gh: &G,
    s: &Settings,
    prs: &[(String, u64)],
) -> Result<BTreeMap<(String, u64), Value>> {
    let mut out = BTreeMap::new();
    for chunk in prs.chunks(CHUNK) {
        let (q, vars) = query(&s.owner, chunk);
        let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let pages = exec::graphql(gh, &q, &vars, false).await?;
        let Some(data) = pages.first().and_then(|p| p.get("data")) else {
            continue;
        };
        for (i, key) in chunk.iter().enumerate() {
            if let Some(p) = data
                .pointer(&format!("/p{i}/pullRequest"))
                .filter(|p| !p.is_null())
            {
                out.insert(key.clone(), p.clone());
            }
        }
    }
    Ok(out)
}

/// A task the answers prove over: its recorded pull request merged at its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub repo: String,
    pub number: u64,
    pub assign_seq: u64,
    pub at: DateTime<Utc>,
    pub pr: u64,
    pub head: String,
    pub merge: Option<String>,
}

impl End {
    pub(crate) fn note(&self, s: &Settings) -> Note {
        let (repo, n, pr, a) = (&self.repo, self.number, self.pr, self.assign_seq);
        let at = self.at.format("%Y-%m-%dT%H:%M:%SZ");
        let body = if pr == n {
            format!(
                "[coord] Landed: {repo}#{n} merged at {at} outside `gh land` (assignments up to {a}); the bridges remove the trees."
            )
        } else {
            format!(
                "[coord] Landed: {repo}#{n}: pull request #{pr} merged at {at} outside `gh land` (assignments up to {a}); the bridges remove the task's trees."
            )
        };
        let mut note = Note::new(s.coord_seat.clone(), Seat::broadcast(), Kind::Landed, body);
        // GitHub's time: a resend is the same message, and the hub drops it.
        note.created_at = utc_stamp(self.at);
        note.repo = Some(repo.clone());
        note.issue = n;
        note.assign_seq = Some(a);
        note.head = Some(self.head.clone()).filter(|h| check_head(h).is_ok());
        note.base = self.merge.clone().filter(|h| check_head(h).is_ok());
        note
    }
}

fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The end `answers` prove for `task` with the pull requests `recorded` for it: one recorded
/// for its newest assignment merged at its recorded head, the others for that assignment
/// answered and none open. Anything unknown is no end.
pub(crate) fn judge(
    task: &TaskKey,
    recorded: &[Recorded],
    answers: &BTreeMap<(String, u64), Value>,
) -> Option<End> {
    let newest = recorded.iter().map(|r| r.assign_seq).max()?;
    let mut merged = None;
    for r in recorded.iter().filter(|r| r.assign_seq == newest) {
        let p = answers.get(&(task.repo.clone(), r.pr))?;
        match text(p, "state")? {
            "OPEN" => return None,
            "MERGED"
                if p.get("number").and_then(Value::as_u64) == Some(r.pr)
                    && text(p, "headRefOid").is_some_and(|h| h.eq_ignore_ascii_case(&r.head)) =>
            {
                let at = text(p, "mergedAt")
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())?
                    .with_timezone(&Utc);
                merged = Some(End {
                    repo: task.repo.clone(),
                    number: task.issue,
                    assign_seq: newest,
                    at,
                    pr: r.pr,
                    head: r.head.clone(),
                    merge: p
                        .pointer("/mergeCommit/oid")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
            _ => {}
        }
    }
    merged
}

/// Pull requests `gh land` recorded in `landed.log`: it sent their notes itself.
fn landed_by_gh_land(log: &str) -> BTreeSet<(String, u64)> {
    log.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace().skip(1);
            let repo = w.next()?;
            let pr = w.next()?.strip_prefix('#')?.parse().ok()?;
            Some((repo.to_string(), pr))
        })
        .collect()
}

async fn save(b: &Bus, rec: &Record, revision: u64) -> std::result::Result<u64, BusError> {
    let text = serde_json::to_string(rec).expect("ends encode");
    b.state_update(KEY_ENDED, &text, revision).await
}

/// Publish the pending ends, then record each with its stream sequence and clear them, in
/// one write. An end a tree's later assignment supersedes is dropped; one already on the
/// stream (a stop after its publish) is recorded with the sequence found there, not sent
/// again. `None`: another coordinator wrote first.
async fn flush(b: &Bus, rec: &mut Record, revision: u64) -> Result<Option<u64>> {
    if rec.pending.is_empty() {
        return Ok(Some(revision));
    }
    let trees = b.trees().await?;
    for n in std::mem::take(&mut rec.pending) {
        let task = n.task();
        let newer = trees
            .iter()
            .any(|t| Some(&t.task) == task.as_ref() && t.assign_seq > n.assign_seq);
        if newer {
            tracing::info!(
                "dropped the {} of {}#{}: a tree records a later assignment",
                n.kind,
                n.repo.as_deref().unwrap_or(""),
                n.issue
            );
            continue;
        }
        let seq = match b
            .retained_note(Some(&Seat::broadcast()), 1, &n.msg_id())
            .await?
        {
            Some(found) => found.seq,
            None => b.send(&n).await?.seq,
        };
        tracing::info!(
            "{} for {}#{} (assignments up to {:?}) at seq {seq}",
            n.kind,
            n.repo.as_deref().unwrap_or(""),
            n.issue,
            n.assign_seq
        );
        rec.sent.insert(
            sent_key(n.repo.as_deref().unwrap_or(""), n.issue, n.assign_seq),
            Sent {
                at: n.created_at.clone(),
                seq,
            },
        );
    }
    match save(b, rec, revision).await {
        Ok(r) => Ok(Some(r)),
        Err(BusError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// One round (docs/protocol.md PROTO-25). `infos`: the open pull requests this round read,
/// when it read them.
pub(crate) async fn round<G: Gh>(
    gh: &G,
    s: &Settings,
    b: &Bus,
    infos: Option<&[PrInfo]>,
) -> Result<()> {
    let (mut rec, revision): (Record, u64) = match b.state_get(KEY_ENDED).await? {
        Some(e) => (
            serde_json::from_str(&e.value).unwrap_or_default(),
            e.revision,
        ),
        None => (Record::default(), 0),
    };
    // Ends a stopped round recorded go first.
    let Some(revision) = flush(b, &mut rec, revision).await? else {
        return Ok(());
    };
    let tasks = tasks(&b.trees().await?, &s.repos);
    let before = rec.clone();
    // Forget the tasks whose trees are gone.
    let live: BTreeSet<String> = tasks.keys().map(|t| task_key(&t.repo, t.issue)).collect();
    rec.recorded.retain(|k, _| live.contains(k));
    rec.sent
        .retain(|k, _| k.rsplit_once('@').is_some_and(|(t, _)| live.contains(t)));
    if let Some(infos) = infos {
        record_ready(b, s, &mut rec, &tasks, infos).await?;
    }
    // The tasks with a fence and recorded pull requests, and no end sent for the newest.
    let asked: Vec<(TaskKey, Vec<Recorded>)> = tasks
        .iter()
        .filter(|(_, t)| t.fence.is_some())
        .filter_map(|(task, t)| {
            let list = rec.recorded.get(&task_key(&task.repo, task.issue))?;
            let newest = list.iter().map(|r| r.assign_seq).max()?;
            // Only a pull request recorded for the task's current assignment can end it.
            if Some(newest) != t.assigned {
                return None;
            }
            let sent = rec
                .sent
                .contains_key(&sent_key(&task.repo, task.issue, Some(newest)));
            (!sent).then(|| (task.clone(), list.clone()))
        })
        .collect();
    if !asked.is_empty() {
        let prs: Vec<(String, u64)> = asked
            .iter()
            .flat_map(|(t, l)| l.iter().map(|r| (t.repo.clone(), r.pr)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let answers = read(gh, s, &prs).await?;
        let ends: Vec<End> = asked
            .iter()
            .filter_map(|(t, l)| judge(t, l, &answers))
            .collect();
        // After the read: a landing that merged during it has its record by now or, done,
        // its line in `landed.log`; the record is read first, as it goes after the line.
        let mut in_flight = BTreeSet::new();
        for e in &ends {
            if progress::read(b, &e.repo, e.pr).await?.is_some() {
                in_flight.insert((e.repo.clone(), e.pr));
            }
        }
        let landed = b
            .state_get(state::KEY_LANDED)
            .await?
            .map(|e| landed_by_gh_land(&e.value))
            .unwrap_or_default();
        for e in ends {
            let key = (e.repo.clone(), e.pr);
            if in_flight.contains(&key) || landed.contains(&key) {
                tracing::info!(task = %task_key(&e.repo, e.number), pr = e.pr, "left to gh land");
                continue;
            }
            rec.pending.push(e.note(s));
            // The pull request's own review trees, fenced by what the registry has of them.
            let pr_task = TaskKey {
                repo: e.repo.clone(),
                issue: e.pr,
            };
            if e.pr != e.number
                && let Some(fence) = tasks.get(&pr_task).and_then(|t| t.fence)
            {
                let review = End {
                    number: e.pr,
                    assign_seq: fence,
                    ..e.clone()
                };
                rec.pending.push(review.note(s));
            }
        }
    }
    if rec == before {
        return Ok(());
    }
    // The ends recorded before any is sent.
    let revision = match save(b, &rec, revision).await {
        Ok(r) => r,
        Err(BusError::Conflict { .. }) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    flush(b, &mut rec, revision).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::settings;
    use serde_json::json;

    const H: &str = "1111111111111111111111111111111111111111";
    const B: &str = "3333333333333333333333333333333333333333";
    const M: &str = "2222222222222222222222222222222222222222";

    fn tree(issue: u64, assign_seq: Option<u64>, seq: Option<u64>) -> TreeRecord {
        TreeRecord {
            host: "h".into(),
            seat: Seat::new("w1").unwrap(),
            task: TaskKey {
                repo: "alpha".into(),
                issue,
            },
            review: false,
            path: "/w".into(),
            branch: Some("codex/q7-x".into()),
            created_at: "20261130T100000Z".into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq,
            handoff_seq: None,
            assign_seq,
        }
    }

    fn t7() -> TaskKey {
        TaskKey {
            repo: "alpha".into(),
            issue: 7,
        }
    }

    fn pr(n: u64, state: &str, head: &str) -> Value {
        json!({"number": n, "state": state,
               "mergedAt": if state == "MERGED" { json!("2026-11-30T12:00:00Z") } else { Value::Null },
               "headRefOid": head,
               "mergeCommit": if state == "MERGED" { json!({"oid": M}) } else { Value::Null }})
    }

    fn rec(pr: u64, head: &str, assign_seq: u64) -> Recorded {
        Recorded {
            pr,
            head: head.into(),
            assign_seq,
        }
    }

    fn answers(list: &[Value]) -> BTreeMap<(String, u64), Value> {
        list.iter()
            .map(|p| {
                (
                    ("alpha".to_string(), p["number"].as_u64().unwrap()),
                    p.clone(),
                )
            })
            .collect()
    }

    /// The fence is the highest effective assignment (a legacy tree's `seq`); a tree with
    /// neither leaves the task without one (review 6123430846: legacy trees).
    #[test]
    fn tasks_take_the_highest_assignment_and_unknown_means_no_fence() {
        let t = tasks(
            &[
                tree(7, Some(40), Some(40)),
                tree(7, Some(55), Some(41)),
                tree(8, None, Some(30)),
                tree(9, Some(20), None),
                tree(9, None, None),
            ],
            &["alpha".into()],
        );
        let get = |n: u64| {
            t[&TaskKey {
                repo: "alpha".into(),
                issue: n,
            }]
                .clone()
        };
        assert_eq!(
            get(7),
            Trees {
                assigned: Some(55),
                fence: Some(55)
            }
        );
        assert_eq!(
            get(8),
            Trees {
                assigned: None,
                fence: Some(30)
            }
        );
        assert_eq!(
            get(9),
            Trees {
                assigned: Some(20),
                fence: None
            }
        );
    }

    #[test]
    fn repositories_are_variables_and_prs_are_asked_by_number() {
        let (q, vars) = query("o", &[("alpha".into(), 12)]);
        assert!(q.starts_with("query Ended($owner: String!, $r0: String!)"));
        assert!(q.contains("pullRequest(number: 12)"));
        assert!(vars.contains(&("r0".into(), "alpha".into())));
        assert!(!q.contains("headRefName"), "never by branch");
    }

    /// The one proof: the recorded pull request merged at its recorded head; the note
    /// carries the assignment it was recorded for.
    #[test]
    fn the_recorded_pull_request_merged_at_its_head_lands_the_task() {
        let e = judge(&t7(), &[rec(12, H, 55)], &answers(&[pr(12, "MERGED", H)])).unwrap();
        assert_eq!((e.pr, e.assign_seq), (12, 55));
        let n = e.note(&settings());
        n.validate().unwrap();
        assert_eq!(
            (n.kind, n.recipient.clone()),
            (Kind::Landed, Seat::broadcast())
        );
        assert_eq!(n.assign_seq, Some(55));
        assert_eq!(n.created_at, "20261130T120000Z");
        assert_eq!((n.head.as_deref(), n.base.as_deref()), (Some(H), Some(M)));
        assert!(
            n.body.starts_with(
                "[coord] Landed: alpha#7: pull request #12 merged at 2026-11-30T12:00:00Z outside `gh land` (assignments up to 55)"
            ),
            "{}",
            n.body
        );
        assert_eq!(
            n.msg_id(),
            e.note(&settings()).msg_id(),
            "a resend is the same message"
        );
    }

    /// Fail-safe (review 6123430846): another head, a closed or open pull request, an
    /// unanswered one, or a second recorded one still open: no end.
    #[test]
    fn anything_but_the_proof_ends_nothing() {
        let one = [rec(12, H, 55)];
        let end = |l: &[Recorded], a: &[Value]| judge(&t7(), l, &answers(a));
        assert_eq!(end(&one, &[pr(12, "MERGED", B)]), None, "another head");
        assert_eq!(end(&one, &[pr(12, "CLOSED", H)]), None, "closed unmerged");
        assert_eq!(end(&one, &[pr(12, "OPEN", H)]), None, "open");
        assert_eq!(end(&one, &[]), None, "no answer");
        let two = [rec(11, B, 55), rec(12, H, 55)];
        let merged = pr(12, "MERGED", H);
        assert_eq!(end(&two, &[pr(11, "OPEN", B), merged.clone()]), None);
        assert_eq!(
            end(&two, std::slice::from_ref(&merged)),
            None,
            "11 unanswered"
        );
        assert!(end(&two, &[pr(11, "CLOSED", B), merged.clone()]).is_some());
        // A pull request recorded for an earlier assignment proves nothing for the newest.
        let older = [rec(12, H, 40), rec(13, B, 55)];
        assert_eq!(end(&older, &[merged, pr(13, "OPEN", B)]), None);
        assert_eq!(end(&[], &[]), None);
    }

    #[test]
    fn landed_log_lists_gh_land_merges() {
        let log =
            format!("20261130T120000Z alpha #12 {M}\nbad line\n20261130T120001Z beta #3 {M}\n");
        let got = landed_by_gh_land(&log);
        assert!(got.contains(&("alpha".to_string(), 12)));
        assert!(got.contains(&("beta".to_string(), 3)));
        assert_eq!(got.len(), 2);
    }
}
