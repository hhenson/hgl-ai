//! Tasks that ended outside `gh land` (hgl-ai#538, docs/protocol.md PROTO-25): the
//! coordinator sends the `landed` or `closed` note `gh land` would have sent, to `all`, so
//! each bridge removes the task's trees (PROTO-14).
//!
//! A task is `(repo, issue, generation)`; the generation is the stream sequence of its
//! `assign` (a review tree's: its `review`), kept in `task.json` and `HGL_TREES`. An end
//! names its generation, and a bridge removes only a tree of that generation, so no end,
//! sent late or again, touches a reassigned task. Evidence (the architect's note on #538):
//!
//! 1. PR proof: the pull request recorded for this task generation, by the repository, its
//!    number and its head from the task's standing `Ready` comment, is merged or closed at
//!    that head. Never a branch name: a fork, or another pull request on a reused branch,
//!    proves nothing. A review tree's pull request is its own number.
//! 2. Issue proof: the issue closed after the generation's newest tree was made, and the
//!    recorded pull request, if any, is not open.
//! 3. Unknown defers: no answer for the task, no recorded pull request where one is needed,
//!    or a recorded one GitHub did not answer for, ends nothing this round.
//! 4. One publisher: a pull request or task with a landing record in flight
//!    (`landing.<repo>.<pr>`), or a pull request in `landed.log`, is `gh land`'s.
//! 5. Replay: an end is recorded (`pending`) before it is sent and cleared with the stream
//!    sequence it was published at; a resend after a stop is the same message, and one
//!    after the hub's duplicate window ends only the same generation.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{Kind, Note, Seat, TreeRecord, check_head, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::table::PrInfo;
use crate::{Result, Settings, progress, state};

/// `HGL_STATE` key of the task generations' recorded pull requests, the ends sent and the
/// ends not yet sent.
pub const KEY_ENDED: &str = "coord.ended";
/// Task generations asked about per query.
const CHUNK: usize = 25;

/// One generation of a task with trees: `repo#number@generation`, implementor or review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gen {
    pub repo: String,
    pub number: u64,
    /// `None`: trees made before generations were recorded.
    pub generation: Option<u64>,
    pub review: bool,
    /// The newest `created_at` of its trees.
    pub newest_tree: Option<DateTime<Utc>>,
}

impl Gen {
    fn key(&self) -> String {
        gen_key(&self.repo, self.number, self.generation)
    }
}

fn gen_key(repo: &str, number: u64, generation: Option<u64>) -> String {
    match generation {
        Some(g) => format!("{repo}#{number}@{g}"),
        None => format!("{repo}#{number}@-"),
    }
}

/// The pull request recorded for a task generation (rule 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Recorded {
    pub pr: u64,
    pub head: String,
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
    /// The pull request each task generation's standing `Ready` named, by [`gen_key`].
    #[serde(default)]
    recorded: BTreeMap<String, Recorded>,
    /// The ends sent, by [`gen_key`], while the generation's trees remain.
    #[serde(default)]
    sent: BTreeMap<String, Sent>,
    /// Ends recorded and not yet published, sent as recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Note>,
}

/// A task generation GitHub says is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub repo: String,
    pub number: u64,
    pub generation: Option<u64>,
    pub kind: Kind,
    pub at: DateTime<Utc>,
    /// The pull request that merged or closed (PR proof).
    pub pr: Option<u64>,
    pub head: Option<String>,
    pub merge: Option<String>,
}

impl End {
    fn key(&self) -> String {
        gen_key(&self.repo, self.number, self.generation)
    }

    pub(crate) fn note(&self, s: &Settings) -> Note {
        let at = self.at.format("%Y-%m-%dT%H:%M:%SZ");
        let generation = self
            .generation
            .map_or(String::new(), |g| format!(" (generation {g})"));
        let (repo, n) = (&self.repo, self.number);
        let body = match (self.kind, self.pr) {
            (Kind::Landed, Some(pr)) if pr != n => format!(
                "[coord] Landed: {repo}#{n}{generation}: pull request #{pr} merged at {at} outside `gh land`; the bridges remove the task's trees."
            ),
            (Kind::Landed, _) => format!(
                "[coord] Landed: {repo}#{n}{generation} merged at {at} outside `gh land`; the bridges remove the task's trees."
            ),
            (_, Some(pr)) if pr != n => format!(
                "[coord] Closed: {repo}#{n}{generation}: pull request #{pr} closed unmerged at {at}; the bridges remove the task's trees (unpushed work is salvaged)."
            ),
            _ => format!(
                "[coord] Closed: {repo}#{n}{generation} closed at {at}; the bridges remove the task's trees (unpushed work is salvaged)."
            ),
        };
        let mut note = Note::new(s.coord_seat.clone(), Seat::broadcast(), self.kind, body);
        // GitHub's time: a resend is the same message, and the hub drops it.
        note.created_at = utc_stamp(self.at);
        note.repo = Some(self.repo.clone());
        note.issue = self.number;
        note.generation = self.generation;
        note.head = self.head.clone().filter(|h| check_head(h).is_ok());
        note.base = self
            .merge
            .clone()
            .filter(|h| self.kind == Kind::Landed && check_head(h).is_ok());
        note
    }
}

/// The protocol's `YYYYMMDDTHHMMSSZ` stamp.
fn parse_stamp(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|t| t.and_utc())
}

/// The task generations of `trees` in configured repositories.
pub(crate) fn generations(trees: &[TreeRecord], repos: &[String]) -> Vec<Gen> {
    let mut by: BTreeMap<(String, u64, Option<u64>, bool), Gen> = BTreeMap::new();
    for t in trees {
        if t.task.issue == 0 || !repos.contains(&t.task.repo) {
            continue;
        }
        let g = by
            .entry((t.task.repo.clone(), t.task.issue, t.generation, t.review))
            .or_insert_with(|| Gen {
                repo: t.task.repo.clone(),
                number: t.task.issue,
                generation: t.generation,
                review: t.review,
                newest_tree: None,
            });
        g.newest_tree = g.newest_tree.max(parse_stamp(&t.created_at));
    }
    by.into_values().collect()
}

/// Record the pull request each standing `Ready` names for its task (rule 1): the task's
/// newest implementor generation with trees, the pull request's number and head. Only
/// pull requests read this round with a `Ready` at their head by a note author count.
fn record_ready(rec: &mut Record, gens: &[Gen], infos: &[PrInfo]) {
    for i in infos {
        let Some(issue) = i.ready_task else { continue };
        let newest = gens
            .iter()
            .filter(|g| !g.review && g.repo == i.row.repo && g.number == issue)
            .filter_map(|g| g.generation)
            .max();
        let Some(generation) = newest else { continue };
        rec.recorded.insert(
            gen_key(&i.row.repo, issue, Some(generation)),
            Recorded {
                pr: i.row.number,
                head: i.row.head.clone(),
            },
        );
    }
}

/// The query for `gens`: each one's issue or pull request, and its recorded pull request.
/// Repositories are variables, never query text.
pub(crate) fn query(
    owner: &str,
    gens: &[(Gen, Option<Recorded>)],
) -> (String, Vec<(String, String)>) {
    let mut decl = String::from("$owner: String!");
    let mut body = String::new();
    let mut vars = vec![("owner".to_string(), owner.to_string())];
    for (i, (g, recorded)) in gens.iter().enumerate() {
        decl.push_str(&format!(", $r{i}: String!"));
        vars.push((format!("r{i}"), g.repo.clone()));
        body.push_str(&format!(
            "  t{i}: repository(owner: $owner, name: $r{i}) {{\n    item: issueOrPullRequest(number: {}) {{ __typename ... on Issue {{ state closedAt }} ... on PullRequest {{ ...P }} }}\n",
            g.number
        ));
        if let Some(r) = recorded {
            body.push_str(&format!(
                "    pr: pullRequest(number: {}) {{ ...P }}\n",
                r.pr
            ));
        }
        body.push_str("  }\n");
    }
    let q = format!(
        "query Ended({decl}) {{\n  rateLimit {{ cost remaining resetAt }}\n{body}}}\nfragment P on PullRequest {{ number state mergedAt closedAt headRefOid mergeCommit {{ oid }} }}"
    );
    (q, vars)
}

fn time(v: &Value, k: &str) -> Option<DateTime<Utc>> {
    v.get(k)
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// A merged or closed pull request `p`: its kind and time.
fn pr_closed(p: &Value) -> Option<(Kind, DateTime<Utc>)> {
    match text(p, "state")? {
        "MERGED" => Some((Kind::Landed, time(p, "mergedAt")?)),
        "CLOSED" => Some((Kind::Closed, time(p, "closedAt")?)),
        _ => None,
    }
}

/// What GitHub's answer `r` says of generation `g` with its recorded pull request: its end,
/// or `None` (open, or not known: rule 3).
pub(crate) fn judge(g: &Gen, recorded: Option<&Recorded>, r: &Value) -> Option<End> {
    let item = r.get("item").filter(|v| !v.is_null())?;
    let end = |kind, at, pr: Option<u64>, p: Option<&Value>| End {
        repo: g.repo.clone(),
        number: g.number,
        generation: g.generation,
        kind,
        at,
        pr,
        head: p.and_then(|p| text(p, "headRefOid")).map(str::to_string),
        merge: p
            .and_then(|p| p.pointer("/mergeCommit/oid"))
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    // Not evidence for trees made after it (rule 2).
    let after_trees = |at: DateTime<Utc>| g.newest_tree.is_some_and(|made| made < at);
    if g.review {
        // A review tree's task is its pull request: the number names it exactly.
        if text(item, "__typename") != Some("PullRequest") {
            return None;
        }
        let (kind, at) = pr_closed(item)?;
        return Some(end(kind, at, Some(g.number), Some(item)));
    }
    // Rule 1: the recorded pull request, merged or closed at the recorded head.
    let recorded_pr = match recorded {
        Some(rec) => Some((rec, r.get("pr").filter(|v| !v.is_null())?)),
        None => None,
    };
    if let Some((rec, p)) = recorded_pr
        && p.get("number").and_then(Value::as_u64) == Some(rec.pr)
        && text(p, "headRefOid").is_some_and(|h| h.eq_ignore_ascii_case(&rec.head))
        && let Some((kind, at)) = pr_closed(p)
        && after_trees(at)
    {
        return Some(end(kind, at, Some(rec.pr), Some(p)));
    }
    // Rule 2: the issue closed after the trees, its recorded pull request not open.
    if text(item, "__typename") == Some("Issue")
        && text(item, "state") == Some("CLOSED")
        && let Some(at) = time(item, "closedAt")
        && after_trees(at)
        && !recorded_pr.is_some_and(|(_, p)| text(p, "state") == Some("OPEN"))
    {
        return Some(end(Kind::Closed, at, None, None));
    }
    None
}

/// The ends GitHub's answers give for `gens`, in chunks of [`CHUNK`].
pub(crate) async fn read<G: Gh>(
    gh: &G,
    s: &Settings,
    gens: &[(Gen, Option<Recorded>)],
) -> Result<Vec<End>> {
    let mut out = Vec::new();
    for chunk in gens.chunks(CHUNK) {
        let (q, vars) = query(&s.owner, chunk);
        let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let pages = exec::graphql(gh, &q, &vars, false).await?;
        let Some(data) = pages.first().and_then(|p| p.get("data")) else {
            continue;
        };
        for (i, (g, recorded)) in chunk.iter().enumerate() {
            if let Some(r) = data.get(format!("t{i}")).filter(|r| !r.is_null())
                && let Some(e) = judge(g, recorded.as_ref(), r)
            {
                out.push(e);
            }
        }
    }
    Ok(out)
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

/// The pull requests and tasks of `repo` with a landing record in flight (rule 4).
async fn landing(b: &Bus, repo: &str) -> Result<(BTreeSet<u64>, BTreeSet<u64>)> {
    let (mut prs, mut tasks) = (BTreeSet::new(), BTreeSet::new());
    let prefix = format!("landing.{repo}.");
    for key in b.state_keys(&prefix).await? {
        let Some(pr) = key
            .strip_prefix(&prefix)
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if let Some(p) = progress::read(b, repo, pr).await? {
            prs.insert(pr);
            tasks.extend(p.task);
        }
    }
    Ok((prs, tasks))
}

async fn save(b: &Bus, rec: &Record, revision: u64) -> std::result::Result<u64, BusError> {
    let text = serde_json::to_string(rec).expect("ends encode");
    b.state_update(KEY_ENDED, &text, revision).await
}

/// Publish the pending ends as recorded, then record each with its stream sequence and
/// clear them, in one write. `None`: another coordinator wrote first.
async fn flush(b: &Bus, rec: &mut Record, revision: u64) -> Result<Option<u64>> {
    if rec.pending.is_empty() {
        return Ok(Some(revision));
    }
    for n in std::mem::take(&mut rec.pending) {
        let receipt = b.send(&n).await?;
        tracing::info!(
            "sent {} for {}#{} generation {:?} at seq {}",
            n.kind,
            n.repo.as_deref().unwrap_or(""),
            n.issue,
            n.generation,
            receipt.seq
        );
        rec.sent.insert(
            gen_key(n.repo.as_deref().unwrap_or(""), n.issue, n.generation),
            Sent {
                at: n.created_at.clone(),
                seq: receipt.seq,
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
    // Ends a stopped round recorded go first, as recorded.
    let Some(revision) = flush(b, &mut rec, revision).await? else {
        return Ok(());
    };
    let gens = generations(&b.trees().await?, &s.repos);
    let before = rec.clone();
    // Forget the generations whose trees are gone.
    let live: BTreeSet<String> = gens.iter().map(Gen::key).collect();
    rec.sent.retain(|k, _| live.contains(k));
    rec.recorded.retain(|k, _| live.contains(k));
    if let Some(infos) = infos {
        record_ready(&mut rec, &gens, infos);
    }
    let asked: Vec<(Gen, Option<Recorded>)> = gens
        .into_iter()
        .filter(|g| !rec.sent.contains_key(&g.key()))
        .map(|g| {
            let r = rec.recorded.get(&g.key()).cloned();
            (g, r)
        })
        .collect();
    if !asked.is_empty() {
        let ends = read(gh, s, &asked).await?;
        // After the read: a landing that merged during it has its record by now or, done,
        // its line in `landed.log`; the record is read first, as it goes after the line.
        let mut landings = BTreeMap::new();
        for e in &ends {
            if !landings.contains_key(&e.repo) {
                landings.insert(e.repo.clone(), landing(b, &e.repo).await?);
            }
        }
        let landed = b
            .state_get(state::KEY_LANDED)
            .await?
            .map(|e| landed_by_gh_land(&e.value))
            .unwrap_or_default();
        for e in ends {
            let (prs, tasks) = &landings[&e.repo];
            let gh_lands = tasks.contains(&e.number)
                || e.pr
                    .is_some_and(|pr| prs.contains(&pr) || landed.contains(&(e.repo.clone(), pr)));
            if gh_lands {
                tracing::info!(task = %e.key(), pr = ?e.pr, "left to gh land");
                continue;
            }
            rec.pending.push(e.note(s));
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
    use hgl_ai_proto::TaskKey;
    use serde_json::json;

    const H: &str = "1111111111111111111111111111111111111111";
    const B: &str = "3333333333333333333333333333333333333333";
    const M: &str = "2222222222222222222222222222222222222222";

    fn tree(issue: u64, review: bool, generation: Option<u64>, created: &str) -> TreeRecord {
        TreeRecord {
            host: "h".into(),
            seat: Seat::new("w1").unwrap(),
            task: TaskKey {
                repo: "alpha".into(),
                issue,
            },
            review,
            path: "/w".into(),
            branch: Some("codex/q7-x".into()),
            created_at: created.into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq: None,
            handoff_seq: None,
            generation,
        }
    }

    fn gen7() -> Gen {
        generations(
            &[tree(7, false, Some(40), "20261130T100000Z")],
            &["alpha".into()],
        )
        .remove(0)
    }

    fn pr(n: u64, state: &str, at: &str, head: &str) -> Value {
        json!({"number": n, "state": state,
               "mergedAt": if state == "MERGED" { json!(at) } else { Value::Null },
               "closedAt": if state == "OPEN" { Value::Null } else { json!(at) },
               "headRefOid": head,
               "mergeCommit": if state == "MERGED" { json!({"oid": M}) } else { Value::Null }})
    }

    fn issue(state: &str, closed: Option<&str>) -> Value {
        json!({"__typename": "Issue", "state": state, "closedAt": closed})
    }

    fn rec12() -> Recorded {
        Recorded {
            pr: 12,
            head: H.into(),
        }
    }

    #[test]
    fn generations_group_trees_by_task_generation_and_kind() {
        let mut other = tree(9, false, None, "x");
        other.task.repo = "elsewhere".into();
        let g = generations(
            &[
                tree(7, false, Some(40), "20261130T100000Z"),
                tree(7, false, Some(40), "20261130T110000Z"),
                tree(7, false, Some(55), "20261201T100000Z"),
                tree(7, true, Some(41), "20261130T100000Z"),
                other,
            ],
            &["alpha".into()],
        );
        let keys: Vec<(String, bool)> = g.iter().map(|g| (g.key(), g.review)).collect();
        assert_eq!(
            keys,
            [
                ("alpha#7@40".into(), false),
                ("alpha#7@41".into(), true),
                ("alpha#7@55".into(), false)
            ]
        );
        assert_eq!(g[0].newest_tree, parse_stamp("20261130T110000Z"));
    }

    #[test]
    fn repositories_are_variables_and_the_recorded_pr_is_asked_by_number() {
        let (q, vars) = query("o", &[(gen7(), Some(rec12()))]);
        assert!(q.starts_with("query Ended($owner: String!, $r0: String!)"));
        assert!(q.contains("issueOrPullRequest(number: 7)"));
        assert!(q.contains("pr: pullRequest(number: 12) { ...P }"));
        assert!(vars.contains(&("r0".into(), "alpha".into())));
        assert!(!q.contains("headRefName"), "never by branch");
    }

    /// Rule 1: the recorded pull request merged in the UI at its recorded head lands the
    /// generation; the note names it.
    #[test]
    fn the_recorded_pull_request_merged_at_its_head_lands_the_generation() {
        let r =
            json!({"item": issue("OPEN", None), "pr": pr(12, "MERGED", "2026-11-30T12:00:00Z", H)});
        let e = judge(&gen7(), Some(&rec12()), &r).unwrap();
        assert_eq!(
            (e.kind, e.pr, e.generation),
            (Kind::Landed, Some(12), Some(40))
        );
        let n = e.note(&settings());
        n.validate().unwrap();
        assert_eq!(n.recipient, Seat::broadcast());
        assert_eq!(n.generation, Some(40));
        assert_eq!(n.created_at, "20261130T120000Z");
        assert_eq!((n.head.as_deref(), n.base.as_deref()), (Some(H), Some(M)));
        assert!(
            n.body.starts_with(
                "[coord] Landed: alpha#7 (generation 40): pull request #12 merged at 2026-11-30T12:00:00Z"
            ),
            "{}",
            n.body
        );
        // The same end is the same message; another generation's is another.
        assert_eq!(n.msg_id(), e.note(&settings()).msg_id());
        let mut other = e.clone();
        other.generation = Some(41);
        assert_ne!(n.msg_id(), other.note(&settings()).msg_id());
        // Closed unmerged at its head: `closed`.
        let r =
            json!({"item": issue("OPEN", None), "pr": pr(12, "CLOSED", "2026-11-30T12:00:00Z", H)});
        let e = judge(&gen7(), Some(&rec12()), &r).unwrap();
        assert_eq!((e.kind, e.pr), (Kind::Closed, Some(12)));
        assert_eq!(e.note(&settings()).base, None);
        assert!(
            e.note(&settings())
                .body
                .contains("pull request #12 closed unmerged")
        );
    }

    /// Review 6123144403, P1: another pull request, or the recorded one at another head,
    /// proves nothing; nor does a merge older than the generation's trees.
    #[test]
    fn only_the_recorded_pull_request_at_its_head_proves_an_end() {
        let open = issue("OPEN", None);
        // PR 99 merged at head B on the same branch: not the recorded PR.
        let r = json!({"item": open, "pr": pr(99, "MERGED", "2026-11-30T12:00:00Z", B)});
        assert_eq!(judge(&gen7(), Some(&rec12()), &r), None);
        // The recorded PR merged at another head than its Ready named.
        let r = json!({"item": open, "pr": pr(12, "MERGED", "2026-11-30T12:00:00Z", B)});
        assert_eq!(judge(&gen7(), Some(&rec12()), &r), None);
        // Merged before the generation's trees were made.
        let r = json!({"item": open, "pr": pr(12, "MERGED", "2026-11-30T09:00:00Z", H)});
        assert_eq!(judge(&gen7(), Some(&rec12()), &r), None);
        // Open.
        let r = json!({"item": open, "pr": pr(12, "OPEN", "", H)});
        assert_eq!(judge(&gen7(), Some(&rec12()), &r), None);
    }

    /// Rule 3 (review 6123144403, P1): no recorded pull request, or no answer for it, ends
    /// nothing while the issue is open; a branch is never looked at.
    #[test]
    fn unknown_defers() {
        let open = json!({"item": issue("OPEN", None)});
        assert_eq!(judge(&gen7(), None, &open), None);
        assert_eq!(
            judge(&gen7(), Some(&rec12()), &open),
            None,
            "no answer for the PR"
        );
        assert_eq!(judge(&gen7(), None, &json!({"item": null})), None);
        let mut no_branch = gen7();
        no_branch.generation = None;
        assert_eq!(judge(&no_branch, None, &open), None);
    }

    /// Rule 2 (review 6123144403, P2): the issue's own close after the generation's trees
    /// ends it, whatever older merge there was; not while its recorded PR is open, and not
    /// a close older than the trees.
    #[test]
    fn a_later_issue_close_ends_the_generation() {
        let closed = issue("CLOSED", Some("2026-11-30T13:00:00Z"));
        let e = judge(&gen7(), None, &json!({"item": closed})).unwrap();
        assert_eq!((e.kind, e.pr, e.generation), (Kind::Closed, None, Some(40)));
        assert_eq!(utc_stamp(e.at), "20261130T130000Z");
        assert!(
            e.note(&settings()).body.starts_with(
                "[coord] Closed: alpha#7 (generation 40) closed at 2026-11-30T13:00:00Z"
            )
        );
        // Its recorded PR, merged at another head long before: the close still ends it.
        let old = pr(12, "MERGED", "2026-11-01T00:00:00Z", B);
        let e = judge(&gen7(), Some(&rec12()), &json!({"item": closed, "pr": old})).unwrap();
        assert_eq!(e.kind, Kind::Closed);
        // Its recorded PR open: not yet.
        let open = pr(12, "OPEN", "", H);
        assert_eq!(
            judge(
                &gen7(),
                Some(&rec12()),
                &json!({"item": closed, "pr": open})
            ),
            None
        );
        // Closed before the generation's trees (a reopened issue's earlier close).
        let early = issue("CLOSED", Some("2026-11-30T09:00:00Z"));
        assert_eq!(judge(&gen7(), None, &json!({"item": early})), None);
    }

    #[test]
    fn a_review_tree_ends_with_its_own_pull_request() {
        let mut g = gen7();
        g.review = true;
        let mut item = pr(7, "MERGED", "2026-11-30T12:00:00Z", B);
        item["__typename"] = json!("PullRequest");
        let e = judge(&g, None, &json!({"item": item})).unwrap();
        assert_eq!((e.kind, e.pr), (Kind::Landed, Some(7)));
        let mut open = pr(7, "OPEN", "", B);
        open["__typename"] = json!("PullRequest");
        assert_eq!(judge(&g, None, &json!({"item": open})), None);
        assert_eq!(
            judge(
                &g,
                None,
                &json!({"item": issue("CLOSED", Some("2026-11-30T13:00:00Z"))})
            ),
            None
        );
    }

    #[test]
    fn a_standing_ready_records_the_pull_request_for_the_newest_generation() {
        let gens = generations(
            &[
                tree(7, false, Some(40), "20261130T100000Z"),
                tree(7, false, Some(55), "20261201T100000Z"),
                tree(7, true, Some(60), "20261201T100000Z"),
            ],
            &["alpha".into()],
        );
        let info = |number: u64, head: &str, ready_task: Option<u64>| PrInfo {
            risk_high: false,
            row: crate::table::Row {
                repo: "alpha".into(),
                number,
                head: head.into(),
                draft: false,
                bot: crate::bot::BotState::Clean,
                unresolved: 0,
                checks: crate::table::Checks::Pass,
                updated: "20261128T120000Z".into(),
                detail: Default::default(),
            },
            branch: "codex/q7-x".into(),
            base: "main".into(),
            note: None,
            ready_at: None,
            ready_cleared: None,
            ready_task,
            url: String::new(),
            review_url: None,
        };
        let mut rec = Record::default();
        record_ready(
            &mut rec,
            &gens,
            &[
                info(12, H, Some(7)),
                info(13, B, None),
                info(14, B, Some(8)),
            ],
        );
        assert_eq!(
            rec.recorded.into_iter().collect::<Vec<_>>(),
            [("alpha#7@55".to_string(), rec12())]
        );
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
