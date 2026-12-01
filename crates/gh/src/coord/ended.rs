//! Tasks that ended outside `gh land` (hgl-ai#538, docs/protocol.md PROTO-25): a pull
//! request merged in the GitHub UI or by another route, a pull request or issue closed.
//! Each round reads, in one GraphQL query, the state of every task that still has a tree in
//! `HGL_TREES`, and sends the `landed` or `closed` note to `all` that `gh land` would have
//! sent, so each bridge removes the task's trees (PROTO-14). A note's `created_at` is
//! GitHub's merge or close time, so a resend has the same message id and the hub drops the
//! copy. `HGL_STATE/coord.ended` records what was sent while the task's trees remain, and
//! the daily reclaim pass's notes from before they are sent until they are.
//!
//! A task is ended only on evidence that names it (review 6122762587): its own issue or
//! pull request closed, or a pull request from its branch in its own repository (not a
//! fork's branch of the same name) that closed after its trees were made and after its last
//! note, with no open pull request on any of its branches. A read that does not cover every
//! branch, or every closed pull request of one, ends nothing and reclaims nothing. A pull
//! request with a landing record (`landing.<repo>.<pr>`) or in `landed.log` is `gh land`'s.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::Reclaim;
use hgl_ai_proto::{Kind, Note, Seat, TreeRecord, check_head, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::{Result, Settings, progress, state};

/// `HGL_STATE` key of the ends sent, the last reclaim pass and its notes not yet sent.
pub const KEY_ENDED: &str = "coord.ended";
/// Tasks asked about per query.
const CHUNK: usize = 25;
/// A task with more branches than this is not judged: its read would not cover them all.
const MAX_BRANCHES: usize = 8;
/// Closed and merged pull requests read per branch, latest first; more is incomplete.
const BRANCH_CLOSED: usize = 20;

/// A task with trees: `repo#number`, the trees' branches and creation stamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Task {
    pub repo: String,
    pub number: u64,
    /// Every tree of the task is a reviewer's.
    pub review: bool,
    /// Every implementor tree's branch.
    pub branches: Vec<String>,
    /// The newest `created_at` of the task's trees.
    pub newest_tree: Option<DateTime<Utc>>,
    /// The last note about the task, when known (`HGL_STATE/tasks`).
    pub last_note: Option<DateTime<Utc>>,
}

impl Task {
    /// The later of the last note and the newest tree.
    fn last_active(&self) -> Option<DateTime<Utc>> {
        self.last_note.max(self.newest_tree)
    }

    fn key(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }
}

/// A task GitHub says is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub repo: String,
    pub number: u64,
    pub kind: Kind,
    pub at: DateTime<Utc>,
    /// The pull request that merged or closed, when one did.
    pub pr: Option<u64>,
    pub head: Option<String>,
    pub merge: Option<String>,
    /// Reclaimed by the daily pass: how long the task saw no note.
    pub idle: Option<chrono::Duration>,
}

impl End {
    fn key(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }

    fn stamp(&self) -> String {
        utc_stamp(self.at)
    }

    pub(crate) fn note(&self, s: &Settings) -> Note {
        let at = self.at.format("%Y-%m-%dT%H:%M:%SZ");
        let body = match (self.kind, self.pr) {
            _ if let Some(idle) = self.idle => format!(
                "[coord] Closed: {}#{}: reclaimed, no note for {} and no open pull request; the bridges remove the task's trees (unpushed work is salvaged).",
                self.repo,
                self.number,
                days(idle)
            ),
            (Kind::Landed, Some(pr)) if pr != self.number => format!(
                "[coord] Landed: {}#{}: pull request #{pr} merged at {at} outside `gh land`; the bridges remove the task's trees.",
                self.repo, self.number
            ),
            (Kind::Landed, _) => format!(
                "[coord] Landed: {}#{} merged at {at} outside `gh land`; the bridges remove the task's trees.",
                self.repo, self.number
            ),
            (_, Some(pr)) if pr != self.number => format!(
                "[coord] Closed: {}#{}: pull request #{pr} closed unmerged at {at}, none open; the bridges remove the task's trees (unpushed work is salvaged).",
                self.repo, self.number
            ),
            _ => format!(
                "[coord] Closed: {}#{} closed at {at}; the bridges remove the task's trees.",
                self.repo, self.number
            ),
        };
        let mut n = Note::new(s.coord_seat.clone(), Seat::broadcast(), self.kind, body);
        // GitHub's time (the pass's, for a reclaim): a resend is the same message and the
        // hub drops it.
        n.created_at = self.stamp();
        n.repo = Some(self.repo.clone());
        n.issue = self.number;
        n.head = self.head.clone().filter(|h| check_head(h).is_ok());
        n.base = self
            .merge
            .clone()
            .filter(|h| self.kind == Kind::Landed && check_head(h).is_ok());
        n
    }
}

/// The tasks of `trees` in configured repositories, by `repo#number`.
pub(crate) fn tasks(trees: &[TreeRecord], repos: &[String]) -> Vec<Task> {
    let mut by: BTreeMap<(String, u64), Task> = BTreeMap::new();
    for t in trees {
        if t.task.issue == 0 || !repos.contains(&t.task.repo) {
            continue;
        }
        let task = by
            .entry((t.task.repo.clone(), t.task.issue))
            .or_insert_with(|| Task {
                repo: t.task.repo.clone(),
                number: t.task.issue,
                review: true,
                branches: Vec::new(),
                newest_tree: None,
                last_note: None,
            });
        task.review &= t.review;
        if !t.review
            && let Some(b) = t.branch.as_deref().filter(|b| !b.is_empty())
            && !task.branches.iter().any(|x| x == b)
        {
            task.branches.push(b.to_string());
        }
        let made = parse_stamp(&t.created_at);
        task.newest_tree = match (task.newest_tree, made) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
    by.into_values().collect()
}

/// The query for `tasks`, and its variables (repositories and branches are variables,
/// never query text). Per branch: how many pull requests are open (any head repository:
/// a fork's open one keeps the task too), and its latest closed and merged ones with their
/// head repository.
pub(crate) fn query(owner: &str, tasks: &[Task]) -> (String, Vec<(String, String)>) {
    let mut decl = String::from("$owner: String!");
    let mut body = String::new();
    let mut vars = vec![("owner".to_string(), owner.to_string())];
    for (i, t) in tasks.iter().enumerate() {
        decl.push_str(&format!(", $r{i}: String!"));
        vars.push((format!("r{i}"), t.repo.clone()));
        body.push_str(&format!(
            "  t{i}: repository(owner: $owner, name: $r{i}) {{\n    item: issueOrPullRequest(number: {}) {{ __typename ... on Issue {{ state closedAt }} ... on PullRequest {{ ...P }} }}\n",
            t.number
        ));
        for (j, b) in t.branches.iter().take(MAX_BRANCHES).enumerate() {
            decl.push_str(&format!(", $b{i}_{j}: String!"));
            vars.push((format!("b{i}_{j}"), b.clone()));
            body.push_str(&format!(
                "    o{j}: pullRequests(headRefName: $b{i}_{j}, states: OPEN) {{ totalCount }}\n    d{j}: pullRequests(headRefName: $b{i}_{j}, states: [MERGED, CLOSED], first: {BRANCH_CLOSED}, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ totalCount nodes {{ ...P }} }}\n"
            ));
        }
        body.push_str("  }\n");
    }
    let q = format!(
        "query Ended({decl}) {{\n  rateLimit {{ cost remaining resetAt }}\n{body}}}\nfragment P on PullRequest {{ number state mergedAt closedAt headRefOid mergeCommit {{ oid }} headRepository {{ nameWithOwner }} }}"
    );
    (q, vars)
}

/// The protocol's `YYYYMMDDTHHMMSSZ` stamp.
fn parse_stamp(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|t| t.and_utc())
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

/// The end a merged or closed pull request `p` makes of task `number`.
fn pr_end(repo: &str, number: u64, p: &Value) -> Option<End> {
    let (kind, at) = match text(p, "state")? {
        "MERGED" => (Kind::Landed, time(p, "mergedAt")?),
        "CLOSED" => (Kind::Closed, time(p, "closedAt")?),
        _ => return None,
    };
    Some(End {
        repo: repo.to_string(),
        number,
        kind,
        at,
        pr: p.get("number").and_then(Value::as_u64),
        head: text(p, "headRefOid").map(str::to_string),
        merge: p
            .pointer("/mergeCommit/oid")
            .and_then(Value::as_str)
            .map(str::to_string),
        idle: None,
    })
}

/// What GitHub's answer for one task (`t<i>` of [`query`]) says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The task is over.
    End(End),
    /// Open, with no open pull request on any branch and no end: idle when quiet.
    Open,
    /// Active (an open pull request), or not known: left alone.
    Keep,
}

/// What GitHub's answer `r` for task `t` of repository `full` (`owner/repo`) says.
pub(crate) fn judge(t: &Task, r: &Value, full: &str) -> Verdict {
    let Some(item) = r.get("item").filter(|v| !v.is_null()) else {
        return Verdict::Keep;
    };
    if text(item, "__typename") == Some("PullRequest") {
        // The task is the pull request (a review tree, or one keyed to the PR): its number
        // names it, whatever its head repository.
        return match pr_end(&t.repo, t.number, item) {
            Some(e) => Verdict::End(e),
            None => Verdict::Keep,
        };
    }
    let branches = t.branches.len();
    let complete = branches <= MAX_BRANCHES
        && (0..branches).all(|j| {
            let d = &r[format!("d{j}")];
            let read = d["nodes"].as_array().map_or(0, Vec::len) as u64;
            d["totalCount"].as_u64().is_some_and(|n| n <= read)
                && r[format!("o{j}")]["totalCount"].as_u64().is_some()
        });
    let open_pr = (0..branches.min(MAX_BRANCHES))
        .any(|j| r[format!("o{j}")]["totalCount"].as_u64() != Some(0));
    // The latest pull request from one of the task's branches in its own repository.
    let own = |p: &&Value| {
        p.pointer("/headRepository/nameWithOwner")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(full))
    };
    let latest = (0..branches.min(MAX_BRANCHES))
        .flat_map(|j| crate::table::nodes(r, &[&format!("d{j}")]))
        .filter(own)
        .filter_map(|p| pr_end(&t.repo, t.number, p))
        .max_by_key(|e| e.at);
    match text(item, "state") {
        Some("CLOSED") => {
            let Some(closed) = time(item, "closedAt") else {
                return Verdict::Keep;
            };
            // The issue's own close ends it; a merge from its branch makes it `landed`.
            let merged = latest.filter(|e| e.kind == Kind::Landed && complete);
            Verdict::End(merged.unwrap_or(End {
                repo: t.repo.clone(),
                number: t.number,
                kind: Kind::Closed,
                at: closed,
                pr: None,
                head: None,
                merge: None,
                idle: None,
            }))
        }
        Some("OPEN") if !t.review => {
            if open_pr {
                return Verdict::Keep;
            }
            if !complete {
                tracing::info!(task = %t.key(), "not every branch pull request read; left alone");
                return Verdict::Keep;
            }
            // The issue is open, but the last pull request from its branch merged (no
            // `Closes #N`) or closed unmerged: the task is over, unless it has work newer
            // than that (a tree made or a note sent after it: a follow-up's), which leaves
            // it open, as one with no pull request yet is.
            match latest {
                Some(e) if t.last_active().is_some_and(|at| at < e.at) => Verdict::End(e),
                _ => Verdict::Open,
            }
        }
        _ => Verdict::Keep,
    }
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

/// What GitHub says of each task: its end, or that it is open with no pull request.
pub(crate) struct Reading {
    pub ends: Vec<End>,
    pub open: Vec<Task>,
}

/// The verdicts GitHub gives for `tasks`, in chunks of [`CHUNK`].
pub(crate) async fn read<G: Gh>(gh: &G, s: &Settings, tasks: &[Task]) -> Result<Reading> {
    let mut out = Reading {
        ends: Vec::new(),
        open: Vec::new(),
    };
    for chunk in tasks.chunks(CHUNK) {
        let (q, vars) = query(&s.owner, chunk);
        let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let pages = exec::graphql(gh, &q, &vars, false).await?;
        let Some(data) = pages.first().and_then(|p| p.get("data")) else {
            continue;
        };
        for (i, t) in chunk.iter().enumerate() {
            let Some(r) = data.get(format!("t{i}")).filter(|r| !r.is_null()) else {
                continue;
            };
            match judge(t, r, &s.full(&t.repo)) {
                Verdict::End(e) => out.ends.push(e),
                Verdict::Open => out.open.push(t.clone()),
                Verdict::Keep => {}
            }
        }
    }
    Ok(out)
}

/// The pull requests and tasks of `repo` with an active landing record: their landing is
/// `gh land`'s to announce (review 6122762587).
async fn landing(b: &Bus, repo: &str) -> Result<BTreeSet<u64>> {
    let mut out = BTreeSet::new();
    let prefix = format!("landing.{repo}.");
    for key in b.state_keys(&prefix).await? {
        let Some(pr) = key
            .strip_prefix(&prefix)
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if let Some(p) = progress::read(b, repo, pr).await? {
            out.insert(pr);
            out.extend(p.task);
        }
    }
    Ok(out)
}

/// `HGL_STATE/coord.ended`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// `repo#number` to the stamp of the end sent.
    #[serde(default)]
    sent: BTreeMap<String, String>,
    /// When the last reclaim pass ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reclaimed_at: Option<DateTime<Utc>>,
    /// The reclaim pass's notes, recorded with the pass before any is sent, and sent as
    /// recorded: a restart sends the same messages, which the hub drops (review 6122762587).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Note>,
}

/// The last note about each task, from `HGL_STATE/tasks` (crates/gh/src/tasks.rs).
fn last_notes(text: &str) -> BTreeMap<(String, u64), DateTime<Utc>> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let at = parse_stamp(f.get(5)?)?;
            Some(((f[0].to_string(), f.get(1)?.parse().ok()?), at))
        })
        .collect()
}

fn days(d: chrono::Duration) -> String {
    format!("{}d", d.num_days())
}

/// The reclaim pass's end of an idle task: `closed`, stamped with the pass's time.
fn reclaimed(t: &Task, now: DateTime<Utc>) -> End {
    End {
        repo: t.repo.clone(),
        number: t.number,
        kind: Kind::Closed,
        at: now,
        pr: None,
        head: None,
        merge: None,
        idle: Some(
            t.last_active()
                .map_or(chrono::Duration::zero(), |at| now - at),
        ),
    }
}

/// The controller's list of what the dry run would reclaim.
fn dry_run_note(s: &Settings, idle: &[Task], now: DateTime<Utc>) -> Note {
    let list: Vec<String> = idle
        .iter()
        .map(|t| {
            let quiet = t.last_active().map_or("?".into(), |at| days(now - at));
            format!(
                "- {}#{}: no note for {quiet}, no open pull request",
                t.repo, t.number
            )
        })
        .collect();
    let mut n = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        format!(
            "[coord] Reclaim (dry run): {} idle tasks would get `closed`, and their trees go (unpushed work salvaged). `[limits] reclaim = \"on\"` does it.\n{}",
            idle.len(),
            list.join("\n")
        ),
    );
    n.created_at = utc_stamp(now);
    n
}

async fn save(b: &Bus, rec: &Record, revision: u64) -> std::result::Result<u64, BusError> {
    let text = serde_json::to_string(rec).expect("ends encode");
    b.state_update(KEY_ENDED, &text, revision).await
}

/// Send the recorded reclaim notes, then clear them. A conflict: another coordinator has
/// the record; it sends them.
async fn flush(b: &Bus, rec: &mut Record, revision: u64) -> Result<Option<u64>> {
    if rec.pending.is_empty() {
        return Ok(Some(revision));
    }
    for n in &rec.pending {
        b.send(n).await?;
        if n.kind.ends_task()
            && let Some(repo) = &n.repo
        {
            rec.sent
                .insert(format!("{repo}#{}", n.issue), n.created_at.clone());
        }
    }
    rec.pending.clear();
    match save(b, rec, revision).await {
        Ok(r) => Ok(Some(r)),
        Err(BusError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// One round (docs/protocol.md PROTO-25): read the tasks with trees, send the ends not sent
/// yet, record them. Once a day (`[limits] reclaim`), the idle tasks too: listed to the
/// controller (`dry-run`), or `closed` (`on`).
pub(crate) async fn round<G: Gh>(gh: &G, s: &Settings, b: &Bus) -> Result<()> {
    round_at(gh, s, b, Utc::now()).await
}

pub(crate) async fn round_at<G: Gh>(
    gh: &G,
    s: &Settings,
    b: &Bus,
    now: DateTime<Utc>,
) -> Result<()> {
    let (mut rec, revision): (Record, u64) = match b.state_get(KEY_ENDED).await? {
        Some(e) => (
            serde_json::from_str(&e.value).unwrap_or_default(),
            e.revision,
        ),
        None => (Record::default(), 0),
    };
    // A pass that stopped before its notes went: they go first, as recorded.
    let Some(mut revision) = flush(b, &mut rec, revision).await? else {
        return Ok(());
    };
    let trees = b.trees().await?;
    let mut tasks = tasks(&trees, &s.repos);
    let before = rec.clone();
    // Forget the ends whose trees are gone: a reopened task may end again.
    let live: BTreeSet<String> = tasks.iter().map(Task::key).collect();
    rec.sent.retain(|k, _| live.contains(k));
    let reclaim_due = s.reclaim != Reclaim::Off
        && rec
            .reclaimed_at
            .is_none_or(|at| now - at >= chrono::Duration::hours(24));
    let mut reclaim = Vec::new();
    if !tasks.is_empty() {
        let notes = b
            .state_get(state::KEY_TASKS)
            .await?
            .map(|e| last_notes(&e.value))
            .unwrap_or_default();
        for t in &mut tasks {
            t.last_note = notes.get(&(t.repo.clone(), t.number)).copied();
        }
        let reading = read(gh, s, &tasks).await?;
        // After the read: a landing that merged during it has its record by now, or (done)
        // its line in `landed.log`; the record is read first, as it goes after the line.
        let mut landings: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        for e in &reading.ends {
            if !landings.contains_key(&e.repo) {
                landings.insert(e.repo.clone(), landing(b, &e.repo).await?);
            }
        }
        let landed = b
            .state_get(state::KEY_LANDED)
            .await?
            .map(|e| landed_by_gh_land(&e.value))
            .unwrap_or_default();
        for e in reading.ends {
            let by_land = [Some(e.number), e.pr].into_iter().flatten().any(|n| {
                landed.contains(&(e.repo.clone(), n))
                    || landings.get(&e.repo).is_some_and(|l| l.contains(&n))
            });
            if by_land || rec.sent.get(&e.key()) == Some(&e.stamp()) {
                continue;
            }
            // Sent before it is recorded: a restart in between resends the same message,
            // which the hub drops.
            b.send(&e.note(s)).await?;
            tracing::info!("sent {} for {} ({})", e.kind, e.key(), e.stamp());
            rec.sent.insert(e.key(), e.stamp());
        }
        if reclaim_due && let Ok(idle) = chrono::Duration::from_std(s.reclaim_idle) {
            let idle: Vec<Task> = reading
                .open
                .into_iter()
                .filter(|t| t.last_active().is_some_and(|at| at < now - idle))
                .filter(|t| !rec.sent.contains_key(&t.key()))
                .collect();
            match s.reclaim {
                Reclaim::On => reclaim.extend(idle.iter().map(|t| reclaimed(t, now).note(s))),
                _ if !idle.is_empty() => reclaim.push(dry_run_note(s, &idle, now)),
                _ => {}
            }
        }
    }
    if reclaim_due {
        rec.reclaimed_at = Some(now);
        rec.pending = reclaim;
    }
    if rec == before {
        return Ok(());
    }
    // The pass and its notes, recorded together before any note is sent.
    revision = match save(b, &rec, revision).await {
        Ok(r) => r,
        // Another coordinator recorded first; its notes have the same ids.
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

    const FULL: &str = "hhenson/alpha";

    fn tree(issue: u64, review: bool, branch: Option<&str>, created: &str) -> TreeRecord {
        TreeRecord {
            host: "h".into(),
            seat: Seat::new("w1").unwrap(),
            task: TaskKey {
                repo: "alpha".into(),
                issue,
            },
            review,
            path: "/w".into(),
            branch: branch.map(str::to_string),
            created_at: created.into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq: None,
            handoff_seq: None,
        }
    }

    const H: &str = "1111111111111111111111111111111111111111";
    const M: &str = "2222222222222222222222222222222222222222";

    fn pr_from(n: u64, state: &str, at: &str, head_repo: &str) -> Value {
        json!({"number": n, "state": state, "mergedAt": if state == "MERGED" { json!(at) } else { Value::Null },
               "closedAt": if state == "OPEN" { Value::Null } else { json!(at) },
               "headRefOid": H, "mergeCommit": if state == "MERGED" { json!({"oid": M}) } else { Value::Null },
               "headRepository": {"nameWithOwner": head_repo}})
    }

    fn pr(n: u64, state: &str, at: &str) -> Value {
        pr_from(n, state, at, FULL)
    }

    /// The answer for a task with one branch: its item, open count and closed pull requests.
    fn answer(item: Value, open: u64, closed: &[Value]) -> Value {
        json!({"item": item, "o0": {"totalCount": open},
               "d0": {"totalCount": closed.len(), "nodes": closed}})
    }

    fn issue(state: &str, closed: Option<&str>) -> Value {
        json!({"__typename": "Issue", "state": state, "closedAt": closed})
    }

    fn task(branch: bool) -> Task {
        tasks(
            &[tree(
                7,
                false,
                branch.then_some("codex/q7-x"),
                "20261130T100000Z",
            )],
            &["alpha".into()],
        )
        .remove(0)
    }

    fn end(v: Verdict) -> End {
        match v {
            Verdict::End(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tasks_group_trees_and_skip_other_repositories() {
        let mut other = tree(9, false, None, "x");
        other.task.repo = "elsewhere".into();
        let t = tasks(
            &[
                tree(7, false, Some("b"), "20261130T100000Z"),
                tree(7, true, None, "20261130T110000Z"),
                tree(8, true, None, "20261130T100000Z"),
                other,
            ],
            &["alpha".into()],
        );
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].number, t[0].review), (7, false));
        assert_eq!(t[0].branches, ["b"]);
        assert_eq!(t[0].newest_tree, parse_stamp("20261130T110000Z"));
        assert!(t[1].review);
    }

    #[test]
    fn branches_are_variables_not_query_text() {
        let mut t = task(true);
        t.branches = vec!["x\") { evil }".into()];
        let (q, vars) = query("o", &[t]);
        assert!(!q.contains("evil"), "{q}");
        assert!(vars.iter().any(|(k, v)| k == "b0_0" && v.contains("evil")));
        assert!(q.starts_with("query Ended($owner: String!, $r0: String!, $b0_0: String!)"));
        assert!(q.contains("issueOrPullRequest(number: 7)"));
        assert!(q.contains("o0: pullRequests(headRefName: $b0_0, states: OPEN) { totalCount }"));
        assert!(q.contains("headRepository { nameWithOwner }"));
    }

    #[test]
    fn a_pull_request_merged_in_the_ui_lands_its_review_trees() {
        let mut t = task(false);
        t.review = true;
        let r = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "MERGED",
            "mergedAt": "2026-11-30T12:00:00Z", "closedAt": "2026-11-30T12:00:00Z",
            "headRefOid": H, "mergeCommit": {"oid": M}}});
        let e = end(judge(&t, &r, FULL));
        assert_eq!((e.kind, e.pr), (Kind::Landed, Some(7)));
        let n = e.note(&settings());
        n.validate().unwrap();
        assert_eq!(n.recipient, Seat::broadcast());
        assert_eq!(n.created_at, "20261130T120000Z");
        assert_eq!((n.head.as_deref(), n.base.as_deref()), (Some(H), Some(M)));
        assert!(
            n.body
                .starts_with("[coord] Landed: alpha#7 merged at 2026-11-30T12:00:00Z")
        );
        // The same end is the same message.
        assert_eq!(
            n.msg_id(),
            end(judge(&t, &r, FULL)).note(&settings()).msg_id()
        );
        let open = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "OPEN"}});
        assert_eq!(judge(&t, &open, FULL), Verdict::Keep);
        let closed = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "CLOSED",
            "closedAt": "2026-11-30T12:00:00Z", "mergedAt": null}});
        let e = end(judge(&t, &closed, FULL));
        assert_eq!(e.kind, Kind::Closed);
        assert!(
            e.note(&settings())
                .body
                .starts_with("[coord] Closed: alpha#7 closed at")
        );
    }

    #[test]
    fn a_closed_issue_lands_with_its_merged_branch_or_closes() {
        let t = task(true);
        let closed = issue("CLOSED", Some("2026-11-30T13:00:00Z"));
        let e = end(judge(
            &t,
            &answer(
                closed.clone(),
                0,
                &[pr(12, "MERGED", "2026-11-30T12:59:00Z")],
            ),
            FULL,
        ));
        assert_eq!((e.kind, e.pr), (Kind::Landed, Some(12)));
        assert!(e.note(&settings()).body.contains("pull request #12 merged"));
        let e = end(judge(&t, &answer(closed.clone(), 0, &[]), FULL));
        assert_eq!((e.kind, e.pr), (Kind::Closed, None));
        assert_eq!(e.stamp(), "20261130T130000Z");
        // A fork's merge of the same branch name is not this task's.
        let fork = pr_from(13, "MERGED", "2026-11-30T12:59:00Z", "stranger/alpha");
        let e = end(judge(&t, &answer(closed, 0, &[fork]), FULL));
        assert_eq!((e.kind, e.pr), (Kind::Closed, None));
    }

    #[test]
    fn an_open_issue_ends_only_on_its_own_branch_after_its_work() {
        let t = task(true);
        let open = issue("OPEN", None);
        let after = pr(12, "MERGED", "2026-11-30T12:00:00Z");
        let e = end(judge(
            &t,
            &answer(open.clone(), 0, std::slice::from_ref(&after)),
            FULL,
        ));
        assert_eq!(e.kind, Kind::Landed);
        // A follow-up's open pull request on the branch keeps the task.
        assert_eq!(
            judge(
                &t,
                &answer(open.clone(), 1, std::slice::from_ref(&after)),
                FULL
            ),
            Verdict::Keep
        );
        // A tree made after the merge is a follow-up's.
        let before = pr(12, "MERGED", "2026-11-30T09:00:00Z");
        assert_eq!(
            judge(&t, &answer(open.clone(), 0, &[before]), FULL),
            Verdict::Open
        );
        // A note after the merge is newer work.
        let mut busy = t.clone();
        busy.last_note = parse_stamp("20261130T120500Z");
        assert_eq!(
            judge(
                &busy,
                &answer(open.clone(), 0, std::slice::from_ref(&after)),
                FULL
            ),
            Verdict::Open
        );
        // Review 6122762587: a fork's merged pull request of the same branch name.
        let fork = pr_from(13, "MERGED", "2026-11-30T12:00:00Z", "stranger/alpha");
        assert_eq!(
            judge(&t, &answer(open.clone(), 0, &[fork]), FULL),
            Verdict::Open
        );
        assert_eq!(
            judge(&t, &answer(open.clone(), 0, &[]), FULL),
            Verdict::Open
        );
        assert_eq!(
            judge(&task(false), &json!({"item": open}), FULL),
            Verdict::Open
        );
        // No answer for the task: nothing.
        assert_eq!(judge(&t, &json!({"item": null}), FULL), Verdict::Keep);
    }

    /// Review 6122762587: the branch's only pull request closed unmerged after the work,
    /// none open: the task is `closed`.
    #[test]
    fn an_open_issue_whose_branch_pull_request_closed_unmerged_closes() {
        let t = task(true);
        let open = issue("OPEN", None);
        let closed = pr(12, "CLOSED", "2026-11-30T12:00:00Z");
        let e = end(judge(
            &t,
            &answer(open.clone(), 0, std::slice::from_ref(&closed)),
            FULL,
        ));
        assert_eq!((e.kind, e.pr), (Kind::Closed, Some(12)));
        let n = e.note(&settings());
        assert!(
            n.body.contains("pull request #12 closed unmerged"),
            "{}",
            n.body
        );
        assert_eq!(n.base, None);
        // A successor open: kept. Newer work: not ended, open (idle only when quiet).
        assert_eq!(
            judge(
                &t,
                &answer(open.clone(), 1, std::slice::from_ref(&closed)),
                FULL
            ),
            Verdict::Keep
        );
        let mut newer = t.clone();
        newer.newest_tree = parse_stamp("20261130T130000Z");
        assert_eq!(
            judge(&newer, &answer(open, 0, &[closed]), FULL),
            Verdict::Open
        );
    }

    /// Review 6122762587: a read that does not cover every branch, or every closed pull
    /// request of one, ends nothing and calls nothing idle.
    #[test]
    fn incomplete_coverage_ends_nothing() {
        let open = issue("OPEN", None);
        let mut t = task(true);
        // More closed pull requests than read.
        let mut r = answer(open.clone(), 0, &[pr(12, "MERGED", "2026-11-30T12:00:00Z")]);
        r["d0"]["totalCount"] = json!(BRANCH_CLOSED + 1);
        assert_eq!(judge(&t, &r, FULL), Verdict::Keep);
        // A branch past the query's limit, maybe with an open pull request.
        t.branches = (0..=MAX_BRANCHES).map(|i| format!("b{i}")).collect();
        let mut r = json!({"item": open});
        for j in 0..MAX_BRANCHES {
            r[format!("o{j}")] = json!({"totalCount": 0});
            r[format!("d{j}")] = json!({"totalCount": 0, "nodes": []});
        }
        assert_eq!(judge(&t, &r, FULL), Verdict::Keep);
        let (q, _) = query("o", std::slice::from_ref(&t));
        assert!(
            !q.contains(&format!("$b0_{MAX_BRANCHES}")),
            "only the limit asked"
        );
        // Every branch's open count is read: the fourth one's open pull request counts.
        t.branches.truncate(4);
        let mut r = json!({"item": open});
        for j in 0..4 {
            r[format!("o{j}")] = json!({"totalCount": u64::from(j == 3)});
            r[format!("d{j}")] = json!({"totalCount": 0, "nodes": []});
        }
        assert_eq!(judge(&t, &r, FULL), Verdict::Keep);
        // A missing count is not zero.
        r["o3"] = json!(null);
        assert_eq!(judge(&t, &r, FULL), Verdict::Keep);
    }

    #[test]
    fn idle_notes_name_the_quiet_time() {
        let mut t = task(true);
        t.last_note = parse_stamp("20261130T100000Z");
        let n = reclaimed(&t, parse_stamp("20261214T100000Z").unwrap()).note(&settings());
        assert_eq!(n.kind, Kind::Closed);
        assert!(
            n.body
                .starts_with("[coord] Closed: alpha#7: reclaimed, no note for 14d"),
            "{}",
            n.body
        );
    }

    #[test]
    fn last_notes_read_the_tasks_key() {
        let text = "alpha\t7\tready\tw1\tcontroller\t20261130T100000Z\n# tree\tlab1\tw1\talpha\t7\timplement\t20261128T000000Z\t-\t-\t-\t-\nbad\n";
        let m = last_notes(text);
        assert_eq!(m.len(), 1);
        assert_eq!(
            m[&("alpha".to_string(), 7)],
            parse_stamp("20261130T100000Z").unwrap()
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
