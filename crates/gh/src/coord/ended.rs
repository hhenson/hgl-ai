//! Tasks that ended outside `gh land` (hgl-ai#538): a pull request merged in the GitHub UI
//! or by another route, a pull request or issue closed. Each round reads, in one GraphQL
//! query, the state of every task that still has a tree in `HGL_TREES`, and sends the
//! `landed` or `closed` note to `all` that `gh land` would have sent, so each bridge removes
//! the task's trees (PROTO-14). A note's `created_at` is GitHub's merge or close time, so a
//! resend has the same message id and the hub drops the copy. `HGL_STATE/coord.ended`
//! records what was sent while the task's trees remain.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::Reclaim;
use hgl_ai_proto::{Kind, Note, Seat, TreeRecord, check_head, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::{Result, Settings, state};

/// `HGL_STATE` key of the ends sent and the last reclaim pass.
pub const KEY_ENDED: &str = "coord.ended";
/// Tasks asked about per query.
const CHUNK: usize = 40;
/// Branches of one task asked about.
const BRANCHES: usize = 3;
/// Pull requests of one branch read, newest first.
const BRANCH_PRS: usize = 5;

/// A task with trees: `repo#number`, the trees' branches and creation stamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Task {
    pub repo: String,
    pub number: u64,
    /// Every tree of the task is a reviewer's.
    pub review: bool,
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
}

/// A task GitHub says is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub repo: String,
    pub number: u64,
    pub kind: Kind,
    pub at: DateTime<Utc>,
    /// The merged pull request, for `landed`.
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
            _ => format!(
                "[coord] Closed: {}#{} closed at {at}; the bridges remove the task's trees.",
                self.repo, self.number
            ),
        };
        let mut n = Note::new(s.coord_seat.clone(), Seat::broadcast(), self.kind, body);
        // GitHub's time, not ours: a resend is the same message and the hub drops it.
        n.created_at = self.stamp();
        n.repo = Some(self.repo.clone());
        n.issue = self.number;
        n.head = self.head.clone().filter(|h| check_head(h).is_ok());
        n.base = self.merge.clone().filter(|h| check_head(h).is_ok());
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
            && task.branches.len() < BRANCHES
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
/// never query text).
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
        for (j, b) in t.branches.iter().enumerate() {
            decl.push_str(&format!(", $b{i}_{j}: String!"));
            vars.push((format!("b{i}_{j}"), b.clone()));
            body.push_str(&format!(
                "    b{j}: pullRequests(headRefName: $b{i}_{j}, first: {BRANCH_PRS}, orderBy: {{field: CREATED_AT, direction: DESC}}) {{ nodes {{ ...P }} }}\n"
            ));
        }
        body.push_str("  }\n");
    }
    let q = format!(
        "query Ended({decl}) {{\n  rateLimit {{ cost remaining resetAt }}\n{body}}}\nfragment P on PullRequest {{ number state mergedAt closedAt headRefOid mergeCommit {{ oid }} }}"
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

fn pr_end(repo: &str, number: u64, p: &Value) -> Option<End> {
    let (kind, at) = match text(p, "state")? {
        "MERGED" => (Kind::Landed, time(p, "mergedAt")?),
        "CLOSED" => (Kind::Closed, time(p, "closedAt")?),
        _ => return None,
    };
    let merged = kind == Kind::Landed;
    Some(End {
        repo: repo.to_string(),
        number,
        kind,
        at,
        pr: merged
            .then(|| p.get("number").and_then(Value::as_u64))
            .flatten(),
        head: text(p, "headRefOid").map(str::to_string),
        merge: p
            .pointer("/mergeCommit/oid")
            .and_then(Value::as_str)
            .map(str::to_string),
        idle: None,
    })
}

/// What GitHub's answer for one task (`t<i>` of [`query`]) says: `None` while the task is
/// open or the answer is missing.
pub(crate) fn decide(t: &Task, r: &Value) -> Option<End> {
    let item = r.get("item").filter(|v| !v.is_null())?;
    let branch_prs: Vec<&Value> = (0..t.branches.len())
        .flat_map(|j| crate::table::nodes(r, &[&format!("b{j}")]))
        .collect();
    if text(item, "__typename") == Some("PullRequest") {
        // The task is the pull request (a review tree, or one keyed to the PR).
        return pr_end(&t.repo, t.number, item).map(|mut e| {
            e.pr = e.pr.or(Some(t.number)).filter(|_| e.kind == Kind::Landed);
            e
        });
    }
    let merged = branch_prs
        .iter()
        .filter(|p| text(p, "state") == Some("MERGED"))
        .filter_map(|p| pr_end(&t.repo, t.number, p))
        .max_by_key(|e| e.at);
    match text(item, "state")? {
        "CLOSED" => {
            let closed = time(item, "closedAt")?;
            Some(merged.unwrap_or(End {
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
        // The issue is open but its branch's pull request merged (no `Closes #N`): the
        // task landed, unless the branch has an open pull request again or a tree was
        // made after the merge (a follow-up's).
        "OPEN" if !t.review => {
            let open = branch_prs.iter().any(|p| text(p, "state") == Some("OPEN"));
            let e = merged?;
            (!open && t.newest_tree.is_some_and(|made| made < e.at)).then_some(e)
        }
        _ => None,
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

/// What GitHub says of each task: its end, or that it is idle (open, no open pull request
/// on its branch, no note since `idle_since`).
pub(crate) struct Reading {
    pub ends: Vec<End>,
    pub idle: Vec<Task>,
}

/// Whether `t` is idle: an implementor task whose issue is open, with no open pull
/// request on its branches, and no note or new tree since `since`.
pub(crate) fn is_idle(t: &Task, r: &Value, since: DateTime<Utc>) -> bool {
    let Some(item) = r.get("item").filter(|v| !v.is_null()) else {
        return false;
    };
    let open_pr = (0..t.branches.len())
        .flat_map(|j| crate::table::nodes(r, &[&format!("b{j}")]))
        .any(|p| text(p, "state") == Some("OPEN"));
    !t.review
        && text(item, "__typename") == Some("Issue")
        && text(item, "state") == Some("OPEN")
        && !open_pr
        && t.last_active().is_some_and(|at| at < since)
}

/// The ends GitHub reports for `tasks`, in chunks of [`CHUNK`]; idle tasks when
/// `idle_since` is given.
pub(crate) async fn read<G: Gh>(
    gh: &G,
    s: &Settings,
    tasks: &[Task],
    idle_since: Option<DateTime<Utc>>,
) -> Result<Reading> {
    let mut out = Reading {
        ends: Vec::new(),
        idle: Vec::new(),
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
            if let Some(e) = decide(t, r) {
                out.ends.push(e);
            } else if idle_since.is_some_and(|since| is_idle(t, r, since)) {
                out.idle.push(t.clone());
            }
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

/// One round (docs/protocol.md PROTO-25): read the tasks with trees, send the ends not sent yet, record them. Once a
/// day (`[limits] reclaim`), the idle tasks too: listed to the controller (`dry-run`), or
/// `closed` (`on`).
pub(crate) async fn round<G: Gh>(gh: &G, s: &Settings, b: &Bus) -> Result<()> {
    round_at(gh, s, b, Utc::now()).await
}

pub(crate) async fn round_at<G: Gh>(
    gh: &G,
    s: &Settings,
    b: &Bus,
    now: DateTime<Utc>,
) -> Result<()> {
    let trees = b.trees().await?;
    let mut tasks = tasks(&trees, &s.repos);
    let (mut rec, revision): (Record, u64) = match b.state_get(KEY_ENDED).await? {
        Some(e) => (
            serde_json::from_str(&e.value).unwrap_or_default(),
            e.revision,
        ),
        None => (Record::default(), 0),
    };
    let before = rec.clone();
    // Forget the ends whose trees are gone: a reopened task may end again.
    let live: BTreeSet<String> = tasks
        .iter()
        .map(|t| format!("{}#{}", t.repo, t.number))
        .collect();
    rec.sent.retain(|k, _| live.contains(k));
    let reclaim_due = s.reclaim != Reclaim::Off
        && rec
            .reclaimed_at
            .is_none_or(|at| now - at >= chrono::Duration::hours(24));
    if !tasks.is_empty() {
        let landed = b
            .state_get(state::KEY_LANDED)
            .await?
            .map(|e| landed_by_gh_land(&e.value))
            .unwrap_or_default();
        let idle_since = if reclaim_due {
            let notes = b
                .state_get(state::KEY_TASKS)
                .await?
                .map(|e| last_notes(&e.value))
                .unwrap_or_default();
            for t in &mut tasks {
                t.last_note = notes.get(&(t.repo.clone(), t.number)).copied();
            }
            chrono::Duration::from_std(s.reclaim_idle)
                .ok()
                .map(|idle| now - idle)
        } else {
            None
        };
        let reading = read(gh, s, &tasks, idle_since).await?;
        let mut ends = reading.ends;
        if reclaim_due {
            match s.reclaim {
                Reclaim::On => ends.extend(reading.idle.iter().map(|t| reclaimed(t, now))),
                _ if !reading.idle.is_empty() => {
                    b.send(&dry_run_note(s, &reading.idle, now)).await?;
                }
                _ => {}
            }
        }
        for e in ends {
            let by_land = [Some(e.number), e.pr]
                .into_iter()
                .flatten()
                .any(|n| landed.contains(&(e.repo.clone(), n)));
            if by_land || rec.sent.contains_key(&e.key()) && e.idle.is_some() {
                continue;
            }
            if rec.sent.get(&e.key()) == Some(&e.stamp()) {
                continue;
            }
            // Sent before it is recorded: a restart in between resends the same message,
            // which the hub drops.
            b.send(&e.note(s)).await?;
            tracing::info!("sent {} for {} ({})", e.kind, e.key(), e.stamp());
            rec.sent.insert(e.key(), e.stamp());
        }
    }
    if reclaim_due {
        rec.reclaimed_at = Some(now);
    }
    if rec == before {
        return Ok(());
    }
    let text = serde_json::to_string(&rec).expect("ends encode");
    match b.state_update(KEY_ENDED, &text, revision).await {
        // Another coordinator recorded first; its notes have the same ids.
        Ok(_) | Err(BusError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::settings;
    use hgl_ai_proto::TaskKey;
    use serde_json::json;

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

    fn pr(n: u64, state: &str, at: &str) -> Value {
        json!({"number": n, "state": state, "mergedAt": if state == "MERGED" { json!(at) } else { Value::Null },
               "closedAt": if state == "OPEN" { Value::Null } else { json!(at) },
               "headRefOid": H, "mergeCommit": if state == "MERGED" { json!({"oid": M}) } else { Value::Null }})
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
    }

    #[test]
    fn a_pull_request_merged_in_the_ui_lands_its_review_trees() {
        let mut t = task(false);
        t.review = true;
        let r = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "MERGED",
            "mergedAt": "2026-11-30T12:00:00Z", "closedAt": "2026-11-30T12:00:00Z",
            "headRefOid": H, "mergeCommit": {"oid": M}}});
        let e = decide(&t, &r).unwrap();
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
            decide(&t, &r).unwrap().note(&settings()).msg_id()
        );
        let open = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "OPEN"}});
        assert_eq!(decide(&t, &open), None);
        let closed = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "CLOSED",
            "closedAt": "2026-11-30T12:00:00Z", "mergedAt": null}});
        let e = decide(&t, &closed).unwrap();
        assert_eq!((e.kind, e.pr), (Kind::Closed, None));
        assert!(
            e.note(&settings())
                .body
                .starts_with("[coord] Closed: alpha#7 closed at")
        );
    }

    #[test]
    fn a_closed_issue_lands_with_its_merged_branch_or_closes() {
        let t = task(true);
        let issue =
            json!({"__typename": "Issue", "state": "CLOSED", "closedAt": "2026-11-30T13:00:00Z"});
        let e = decide(
            &t,
            &json!({"item": issue, "b0": {"nodes": [pr(12, "MERGED", "2026-11-30T12:59:00Z")]}}),
        )
        .unwrap();
        assert_eq!((e.kind, e.pr), (Kind::Landed, Some(12)));
        assert!(e.note(&settings()).body.contains("pull request #12 merged"));
        let e = decide(&t, &json!({"item": issue, "b0": {"nodes": []}})).unwrap();
        assert_eq!((e.kind, e.pr), (Kind::Closed, None));
        assert_eq!(e.stamp(), "20261130T130000Z");
    }

    #[test]
    fn an_open_issue_lands_only_when_its_branch_merged_after_the_trees() {
        let t = task(true);
        let issue = json!({"__typename": "Issue", "state": "OPEN", "closedAt": null});
        let after = pr(12, "MERGED", "2026-11-30T12:00:00Z");
        let e = decide(&t, &json!({"item": issue, "b0": {"nodes": [after]}})).unwrap();
        assert_eq!(e.kind, Kind::Landed);
        // A follow-up's open pull request on the branch keeps the task.
        let reopened = json!({"item": issue, "b0": {"nodes": [pr(13, "OPEN", ""), after]}});
        assert_eq!(decide(&t, &reopened), None);
        // A tree made after the merge is a follow-up's.
        let before = pr(12, "MERGED", "2026-11-30T09:00:00Z");
        assert_eq!(
            decide(&t, &json!({"item": issue, "b0": {"nodes": [before]}})),
            None
        );
        // A closed, unmerged pull request ends nothing while the issue is open.
        let closed = pr(12, "CLOSED", "2026-11-30T12:00:00Z");
        assert_eq!(
            decide(&t, &json!({"item": issue, "b0": {"nodes": [closed]}})),
            None
        );
        assert_eq!(decide(&task(false), &json!({"item": issue})), None);
        // No answer for the task: nothing.
        assert_eq!(decide(&t, &json!({"item": null})), None);
    }

    #[test]
    fn idle_tasks_are_open_with_no_open_pull_request_and_no_recent_note() {
        let mut t = task(true);
        let since = parse_stamp("20261201T000000Z").unwrap();
        let issue = json!({"__typename": "Issue", "state": "OPEN", "closedAt": null});
        let quiet =
            json!({"item": issue, "b0": {"nodes": [pr(12, "CLOSED", "2026-11-20T00:00:00Z")]}});
        assert!(is_idle(&t, &quiet, since), "the tree is older and no note");
        t.last_note = parse_stamp("20261201T100000Z");
        assert!(!is_idle(&t, &quiet, since), "a recent note");
        t.last_note = None;
        let open = json!({"item": issue, "b0": {"nodes": [pr(13, "OPEN", "")]}});
        assert!(!is_idle(&t, &open, since), "an open pull request");
        let mut review = t.clone();
        review.review = true;
        assert!(!is_idle(&review, &quiet, since));
        let pr_task = json!({"item": {"__typename": "PullRequest", "number": 7, "state": "OPEN"}});
        assert!(!is_idle(&t, &pr_task, since));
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
