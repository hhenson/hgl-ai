//! What is scheduled to land, for the console's page (hgl-ai#599): the train's cars in
//! order, then preferred and Ready candidates, then departures awaiting a newer Ready.
//!
//! The train keeps what its gate last said of each pull request in `coord.gate.<repo>`
//! ([`record`], under the landing lock). The coordinator writes the view as `# pipeline
//! <UTC>` and `# car <JSON>` lines of `HGL_STATE/prs` ([`lines`]) in the same write as the
//! round's table, before the train pass: its read of GitHub and the train state the last
//! pass left belong together. No further GitHub call is made. A gate result, a receipt or a
//! build verdict counts only for the pull request's current head, and the first and last for
//! the current base too (the car ahead's head, else `main`); only why a head left the train
//! is read from an earlier base.

use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::verdict_platform;
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{TreeRecord, Verdict, check_head, utc_now_stamp, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::builds::Observed;
use crate::gate::{Kind, Outcome, SeenReceipt};
use crate::lock::LandLock;
use crate::table::PrInfo;
use crate::train::{Car, MergeKind, Operation, Pending, Train};
use crate::{Error, Result, Settings, state, table};

const READ_LINE: &str = "# pipeline ";
const CAR_LINE: &str = "# car\t";
/// Gate results kept per repository, the latest written.
const GATES_KEEP: usize = 64;
/// Candidates and departures shown per repository, after all admitted cars.
const ENTRIES_KEEP: usize = 40;
const REASON_BYTES: usize = 240;
const GATE_BYTES: usize = 480;

fn gate_key(repo: &str) -> String {
    format!("coord.gate.{repo}")
}

/// Text from GitHub or a build, made safe to store and show: one line, redacted, bounded.
fn clean(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in hgl_ai_proto::redact::redact(text).chars() {
        let c = if hgl_ai_proto::redact::is_plain(c.encode_utf8(&mut [0; 4])) {
            c
        } else {
            ' '
        };
        if out.len() + c.len_utf8() > max {
            while out.len() + '…'.len_utf8() > max {
                out.pop();
            }
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// What follows the gate's `reviewed <no|head|parent> [receipt <seat>/<family>]`.
fn after_review(read: &str) -> &str {
    let Some(rest) = read.strip_prefix("reviewed ") else {
        return read;
    };
    let rest = rest.split_once(' ').map_or("", |(_, rest)| rest);
    rest.strip_prefix("receipt ").map_or(rest, |receipt| {
        receipt.split_once(' ').map_or("", |(_, rest)| rest)
    })
}

/// The gate's line without what the row already says: the repository, number and branch,
/// and the read-out up to the review.
fn reason(line: &str) -> String {
    // `... unresolved <n> behind <n> <review> <why>`; an early refusal has no read-out.
    let rest = match line
        .split_once(" unresolved ")
        .and_then(|(_, counts)| counts.split_once(" behind "))
    {
        Some((_, behind)) => after_review(behind.split_once(' ').map_or("", |(_, rest)| rest)),
        None => line
            .split_once('#')
            .and_then(|(_, after)| after.split_once(' '))
            .map_or(line, |(_, why)| why),
    };
    let rest = rest.trim_start_matches([':', ' ']);
    let rest = [
        "BLOCKED",
        "WAIT",
        "CONFLICT",
        "BEHIND",
        "HOLD",
        "WOULD-MERGE",
        "WOULD-UPDATE",
    ]
    .iter()
    .find_map(|word| rest.strip_suffix(word))
    .unwrap_or(rest);
    clean(rest.trim_end_matches([':', ' ']), REASON_BYTES)
}

/// What the gate said of one pull request's head on one base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Seen {
    pr: u64,
    head: String,
    base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    word: String,
    retry: bool,
    approved: bool,
    building: bool,
    skipped: bool,
    reason: String,
    line: String,
}

impl Seen {
    fn of(pr: u64, base: &str, outcome: &Outcome, branch: &str) -> Seen {
        // The branch's name is the author's text: not part of what the page shows.
        // As the gate's prefix shows it: escaped, and cut where long.
        let shown = single_line(branch, 160);
        let line = outcome
            .line
            .replacen(&format!("#{pr} {shown} "), &format!("#{pr} "), 1);
        Seen {
            pr,
            head: outcome.head().to_string(),
            base: base.to_string(),
            prefix: None,
            word: outcome.kind().word().to_string(),
            retry: outcome.retry,
            approved: outcome.approved(),
            building: outcome.waiting_for_verdict,
            skipped: line.contains("local-verdicts-skipped"),
            reason: reason(&line),
            line: clean(&line, GATE_BYTES),
        }
    }
}

impl Seen {
    /// Whether the gate waits for a review of the head: not past the receipt, and blocked
    /// until one comes. Other retries (a head or `main` that moved under the gate) wait
    /// for no reviewer.
    fn awaits_review(&self) -> bool {
        !self.approved && self.retry && self.word == Kind::Blocked.word()
    }
}

fn parse_gates(value: &str) -> Vec<Seen> {
    // An unreadable record is only a missing display: the next result replaces it.
    serde_json::from_str(value).unwrap_or_default()
}

/// Keep the gate's result for the page. The caller holds the repository's landing lock.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record(
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    pr: u64,
    base: &str,
    outcome: &Outcome,
    branch: &str,
    prefix: Option<String>,
) -> Result<()> {
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for gate result".into()));
    }
    let key = gate_key(repo);
    let entry = bus.state_get(&key).await?;
    let mut all = entry
        .as_ref()
        .map(|e| parse_gates(&e.value))
        .unwrap_or_default();
    let mut seen = Seen::of(pr, base, outcome, branch);
    seen.prefix = prefix;
    if all.contains(&seen) {
        return Ok(());
    }
    all.retain(|s| s.pr != pr || s.prefix.is_some() != seen.prefix.is_some());
    all.push(seen);
    let drop = all.len().saturating_sub(GATES_KEEP);
    all.drain(..drop);
    let value = serde_json::to_string(&all)
        .map_err(|_| Error::Invalid("cannot encode gate results".into()))?;
    lock.confirm("gate result write").await?;
    bus.state_update(&key, &value, entry.map_or(0, |e| e.revision))
        .await?;
    Ok(())
}

/// One local build verdict of a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Build {
    platform: String,
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    builder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job: Option<String>,
}

/// One `# car` line, and one row of the train's [`View`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub(crate) repo: String,
    pub(crate) pr: u64,
    /// Place in the order the pull requests will land, from 1, per repository.
    pub(crate) position: usize,
    /// Whether this PR is already in the train.
    pub(crate) car: bool,
    /// Position in the preferred order for admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preference: Option<usize>,
    pub(crate) head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tier: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<String>,
    pub(crate) state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) builds: Vec<Build>,
    /// When it came to this state at this head.
    pub(crate) since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ready: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate: Option<String>,
}

/// What a train pass last showed of its repository, published with the train state
/// (hgl-ai#735) so the console renders a step as soon as the pass makes it, without
/// waiting for the coordinator's next snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// The repository's rows in landing order: its cars first, then pull requests
    /// waiting to enter and those that left.
    pub rows: Vec<Entry>,
}

/// The `# car` lines of a table, by repository and number.
fn previous(table: &str) -> BTreeMap<(String, u64), Entry> {
    table
        .lines()
        .filter_map(|l| serde_json::from_str::<Entry>(l.strip_prefix(CAR_LINE)?).ok())
        .map(|e| ((e.repo.clone(), e.pr), e))
        .collect()
}

/// The published lines of `table`, of the repositories that still have a train: kept
/// when they cannot be made anew.
pub(crate) fn carried(table: &str, s: &Settings) -> String {
    if !s.repos.iter().any(|r| s.train_allowed(r)) {
        return String::new();
    }
    table
        .lines()
        .filter(|l| {
            l.starts_with(READ_LINE)
                || l.strip_prefix(CAR_LINE)
                    .and_then(|json| serde_json::from_str::<Entry>(json).ok())
                    .is_some_and(|e| s.train_allowed(&e.repo))
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

/// What a round's read says of a repository beyond the table's rows.
#[derive(Default)]
struct Read {
    main: Option<String>,
    labels: BTreeMap<u64, Vec<String>>,
}

fn read_of(batch: &Value, index: usize) -> Read {
    let repo = &batch["data"][format!("r{index}")];
    Read {
        main: repo["main"]["target"]["oid"]
            .as_str()
            .filter(|sha| check_head(sha).is_ok())
            .map(String::from),
        labels: table::nodes(repo, &["pullRequests"])
            .iter()
            .filter_map(|pr| {
                let labels = table::nodes(pr, &["labels"])
                    .iter()
                    .filter_map(|l| l["name"].as_str().map(String::from))
                    .collect();
                Some((pr["number"].as_u64()?, labels))
            })
            .collect(),
    }
}

fn tier_of(labels: &[String]) -> Option<u8> {
    [3, 2, 1].into_iter().find(|n| {
        labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&format!("tier-{n}")))
    })
}

/// The label that keeps a pull request off the train (`hold`, `risk-high`, ...).
fn held_by(s: &Settings, repo: &str, labels: &[String]) -> Option<String> {
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));
    s.auto_land_block_labels(repo)
        .iter()
        .map(String::as_str)
        .chain(["risk-high"])
        .find(|name| has(name))
        .map(String::from)
}

/// The implementor seats of a pull request's task, with their families.
fn author_of(trees: &[TreeRecord], repo: &str, branch: &str, pr: u64) -> Vec<(String, String)> {
    let issue = state::pr_task(trees, repo, branch, pr);
    let mut out: Vec<(String, String)> = trees
        .iter()
        .filter(|t| t.task.repo == repo && t.task.issue == issue && !t.review)
        .map(|t| {
            let families: Vec<&str> = t.families.iter().map(|f| f.as_str()).collect();
            (t.seat.to_string(), families.join(","))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The receipts of exactly `head`, from the seat each names (PROTO-19).
fn receipt_of(all: &[SeenReceipt], repo: &str, pr: u64, head: &str) -> Option<String> {
    let mut latest: BTreeMap<&str, String> = BTreeMap::new();
    for r in all.iter().filter(|r| {
        r.receipt.repo == repo
            && r.receipt.pr == pr
            && r.receipt.head == head
            && r.receipt.reviewer.as_str() == r.sender
    }) {
        let verdict = match r.receipt.verdict {
            Verdict::Clean => "clean",
            Verdict::Findings => "findings",
        };
        latest.insert(
            r.sender.as_str(),
            format!("{} ({}): {verdict}", r.sender, r.receipt.family.as_str()),
        );
    }
    (!latest.is_empty()).then(|| {
        clean(
            &latest.into_values().collect::<Vec<_>>().join("; "),
            REASON_BYTES,
        )
    })
}

/// What decides a pull request's state.
struct Facts<'a> {
    car: Option<(usize, &'a Car)>,
    ahead_rebuilding: bool,
    head: &'a str,
    /// The pending train operation on this pull request.
    pending: Option<&'a Pending>,
    /// A landing record: the merge is under way.
    landing: bool,
    held: Option<&'a str>,
    draft: bool,
    ready: bool,
    /// Why it left the train, when it needs a newer Ready to come back.
    left: Option<&'a str>,
    /// What the gate blocked this head on when it left, whatever base it had then.
    left_gate: Option<&'a str>,
    /// The gate's result for exactly this head and base.
    seen: Option<&'a Seen>,
    /// The repository asks for review receipts (`review_receipt`).
    receipts: bool,
    reviewed: bool,
    author: &'a str,
    builds: &'a [Build],
}

fn build_words(builds: &[Build]) -> String {
    builds
        .iter()
        .filter(|b| b.state != "pass")
        .map(|b| {
            let mut text = format!("{} {}", b.platform, b.state);
            if let Some(builder) = &b.builder {
                text.push_str(&format!(" on {builder}"));
            }
            if let Some(job) = &b.job {
                text.push_str(&format!(" ({job})"));
            }
            text
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The state of a pull request and why, in one line.
fn judge(f: &Facts) -> (&'static str, Option<String>) {
    let some = |text: &str| Some(clean(text, REASON_BYTES));
    let gate_reason = |seen: &Seen| (!seen.reason.is_empty()).then(|| seen.reason.clone());
    if f.landing {
        return ("merging", some("the landing is under way"));
    }
    if let Some(pending) = f.pending {
        match pending.op {
            Operation::Merge => {
                return (
                    "merging",
                    some("merging the car ahead or main into the branch"),
                );
            }
            Operation::Sendback => {
                return (
                    "merge-only requested",
                    some(&format!("asking {}", f.author)),
                );
            }
            Operation::Review => {
                return ("waiting for review", some("asking for a merge-only review"));
            }
            Operation::Reset => {
                if let Some(seat) = &pending.reset_asked_of {
                    return (
                        "waiting for author",
                        some(&format!(
                            "from {seat}: reset branch to {} with lease",
                            crate::short(&pending.to)
                        )),
                    );
                }
                if let Some(err) = &pending.last_error {
                    return ("rebuilding", some(&format!("resetting the branch ({err})")));
                }
                return ("rebuilding", some("resetting the branch"));
            }
            _ => return ("blocked", some("leaving the train")),
        }
    }
    if f.car.is_none()
        && let Some(why) = f.left
    {
        let gate = f
            .left_gate
            .map(|reason| format!("; the gate then: {reason}"))
            .unwrap_or_default();
        return (
            "waiting for Ready",
            some(&format!(
                "left the train ({why}); needs a newer Ready{gate}"
            )),
        );
    }
    if let Some(label) = f.held {
        return ("held", some(&format!("label {label}")));
    }
    if let Some((_, car)) = f.car {
        if let Some(ahead) = &car.asked {
            return (
                "waiting for author",
                some(&format!(
                    "from {}: merge {} only",
                    f.author,
                    crate::short(ahead)
                )),
            );
        }
        if car.rebuild {
            return ("rebuilding", some("to be rebuilt on its new base"));
        }
        if f.ahead_rebuilding {
            return (
                "waiting for car ahead",
                some("a predecessor needs rebuilding"),
            );
        }
        if car.head != f.head {
            return ("entered", some("the head moved since the train read it"));
        }
        // The train marks `review_asked` without asking where no receipt is needed, and
        // a gate that waits for no review says itself what holds the car.
        if car.merge == Some(MergeKind::Author)
            && car.review_asked.as_deref() == Some(f.head)
            && f.receipts
            && !f.reviewed
            && f.seen.is_none_or(Seen::awaits_review)
        {
            return ("waiting for review", some("a merge-only review is asked"));
        }
    } else {
        if f.draft {
            return ("not entered", some("draft"));
        }
        if !f.ready {
            return ("not entered", some("not Ready at this head"));
        }
    }
    // The builder may start before the train records a gate result for this pair.
    if f.seen.is_none()
        && f.builds
            .iter()
            .any(|b| matches!(b.state.as_str(), "queued" | "building"))
    {
        return ("waiting for build", some(&build_words(f.builds)));
    }
    let Some(seen) = f.seen else {
        return match f.car {
            Some(_) => ("entered", some("no gate result for this head and base yet")),
            None => ("not entered", some("no gate result for this head yet")),
        };
    };
    if seen.building {
        let builds = build_words(f.builds);
        let why = if builds.is_empty() {
            gate_reason(seen)
        } else {
            some(&builds)
        };
        if seen.prefix.is_some()
            && f.car.is_some_and(|(i, _)| i > 0)
            && f.builds
                .iter()
                .any(|b| matches!(b.state.as_str(), "queued" | "building"))
        {
            return ("building ahead", why);
        }
        return ("waiting for build", why);
    }
    if seen.word == Kind::Hold.word() {
        return ("held", gate_reason(seen));
    }
    if seen.awaits_review() {
        return ("waiting for review", gate_reason(seen));
    }
    if seen.word == Kind::WouldMerge.word() {
        return match f.car {
            Some((0, _)) => ("would merge", None),
            Some(_) => ("would merge", some("after the cars ahead")),
            None => ("not entered", some("passes the gate; not appended yet")),
        };
    }
    if seen.word == Kind::Conflict.word() {
        let state = if f.car.is_some() {
            "entered"
        } else {
            "blocked"
        };
        return (state, some("conflicts with its base"));
    }
    if seen.word == Kind::Behind.word() || seen.word == Kind::WouldUpdate.word() {
        return ("entered", some("to be brought up to its base"));
    }
    if seen.word == Kind::Blocked.word() && !seen.retry {
        return ("blocked", gate_reason(seen));
    }
    if seen.word == Kind::Wait.word()
        && ["checks-not-done:", "required-checks-missing:"]
            .iter()
            .any(|marker| seen.reason.contains(marker))
    {
        return ("waiting for hosted checks", gate_reason(seen));
    }
    ("waiting", gate_reason(seen))
}

/// Everything the entries are made from, read once for all repositories.
struct Round<'a> {
    s: &'a Settings,
    infos: &'a [PrInfo],
    trees: Vec<TreeRecord>,
    receipts: Vec<SeenReceipt>,
    before: BTreeMap<(String, u64), Entry>,
    now: String,
}

async fn builds_of(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
    base: &str,
    recipe: Option<u64>,
) -> Result<Vec<Build>> {
    let mut out = Vec::new();
    for name in &s.gate_rules(repo).verdicts {
        let Some(platform) = verdict_platform(name) else {
            continue;
        };
        let seen = match recipe {
            Some(recipe) => crate::builds::observe(bus, repo, pr, name, head, base, recipe).await?,
            None => Observed::missing(),
        };
        out.push(Build {
            platform: platform.to_string(),
            state: seen.state.into(),
            builder: seen.builder.map(|b| clean(&b, 64)),
            job: seen.job.map(|j| clean(&j, 64)),
        });
    }
    Ok(out)
}

async fn repo_entries(bus: &Bus, round: &Round<'_>, repo: &str, read: &Read) -> Result<Vec<Entry>> {
    let s = round.s;
    let mut order = crate::train::preferred_order(bus, repo).await?;
    let preferred_len = order.len();
    let train: Train = crate::train::read(bus, repo).await?.train;
    let gates = bus
        .state_get(&gate_key(repo))
        .await?
        .map(|e| parse_gates(&e.value))
        .unwrap_or_default();
    let recipe = hgl_ai_build::store::recipe_get(bus, repo, None)
        .await
        .map_err(|_| Error::Invalid("unreadable build recipe".into()))?
        .map(|r| r.revision);
    let info_for = |pr: u64| {
        round
            .infos
            .iter()
            .find(|i| i.row.repo == repo && i.row.number == pr)
    };
    let ready = crate::train::ready_order(round.infos, repo, &train.left);
    for pr in ready
        .iter()
        .filter(|c| crate::train::ready_after_departure(&train.left, c))
        .map(|c| c.number)
        .chain(train.left.iter().map(|left| left.pr))
    {
        if !order.contains(&pr) {
            order.push(pr);
        }
    }
    let waiting = order
        .iter()
        .copied()
        .filter(|pr| !train.cars.iter().any(|c| c.pr == *pr) && info_for(*pr).is_some());
    let listed: Vec<(u64, Option<usize>)> = train
        .cars
        .iter()
        .enumerate()
        .map(|(i, c)| (c.pr, Some(i)))
        .chain(waiting.take(ENTRIES_KEEP).map(|pr| (pr, None)))
        .collect();
    let mut out = Vec::new();
    let first_rebuild = train.cars.iter().position(|c| c.rebuild);
    for (position, (pr, index)) in listed.into_iter().enumerate() {
        let car = index.map(|i| (i, &train.cars[i]));
        let info = info_for(pr);
        let head = match (info, car) {
            (Some(info), _) => info.row.head.clone(),
            (None, Some((_, car))) => car.head.clone(),
            (None, None) => continue,
        };
        if check_head(&head).is_err() {
            continue;
        }
        // The gate builds and judges a car on the car ahead, a newcomer on the last car.
        let ahead = match car {
            Some((0, _)) => None,
            Some((i, _)) => train.cars.get(i - 1),
            None => train.cars.last(),
        };
        let ahead_rebuilding = first_rebuild.is_some_and(|i| i < index.unwrap_or(train.cars.len()));
        let base = match ahead {
            _ if ahead_rebuilding => None,
            Some(ahead) => Some(ahead.head.clone()).filter(|h| check_head(h).is_ok()),
            None => read.main.clone(),
        };
        let prefix = index.filter(|i| *i > 0).and_then(|i| {
            let ahead = &train.cars[..i];
            let current = ahead.iter().all(|c| {
                !c.rebuild && info_for(c.pr).is_some_and(|p| p.row.head == c.head && !p.row.draft)
            });
            let main = read.main.as_deref()?;
            current.then(|| crate::train::ahead::prefix_key(main, ahead))
        });
        let projected = prefix.as_ref().and_then(|prefix| {
            gates
                .iter()
                .find(|g| g.pr == pr && g.head == head && g.prefix.as_ref() == Some(prefix))
        });
        let seen = projected.or_else(|| {
            gates.iter().find(|g| {
                g.pr == pr && g.head == head && g.prefix.is_none() && Some(&g.base) == base.as_ref()
            })
        });
        let base = projected.map(|g| g.base.clone()).or(base);
        let labels = read.labels.get(&pr).map(Vec::as_slice).unwrap_or_default();
        let held = held_by(s, repo, labels);
        let authors = author_of(
            &round.trees,
            repo,
            info.map_or("", |i| i.branch.as_str()),
            pr,
        );
        let seats = authors
            .iter()
            .map(|(seat, _)| seat.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let ready_at = ready.iter().find(|c| c.number == pr).map(|c| c.ready_at);
        // A car the train merged into has no Ready comment at its head: the train's time.
        let since_ready =
            ready_at.or_else(|| car.and_then(|(_, c)| table::parse_time(&c.ready_at)));
        let ready = ready_at.is_some();
        let departure = train.left.iter().rev().find(|l| l.pr == pr);
        let left = departure
            .filter(|l| l.needs_ready(&head, ready_at))
            .map(|l| clean(&l.why, 80));
        // The gate asks no build of a change in skipped paths only.
        let builds = match &base {
            Some(base) if !seen.is_some_and(|s| s.skipped) => {
                builds_of(bus, s, repo, pr, &head, base, recipe).await?
            }
            _ => Vec::new(),
        };
        let receipt = receipt_of(&round.receipts, repo, pr, &head);
        let (state, why) = judge(&Facts {
            car,
            ahead_rebuilding,
            head: &head,
            pending: train.pending.as_ref().filter(|p| p.pr == pr),
            landing: crate::intent::record_exists(bus, repo, pr).await?,
            held: held.as_deref(),
            draft: info.is_some_and(|i| i.row.draft),
            ready,
            left: left.as_deref(),
            left_gate: gates
                .iter()
                .find(|g| {
                    g.pr == pr
                        && g.head == head
                        && g.prefix.is_none()
                        && g.word == Kind::Blocked.word()
                })
                .map(|g| g.reason.as_str()),
            seen,
            receipts: s.gate_rules(repo).receipt,
            reviewed: receipt.is_some(),
            author: if seats.is_empty() {
                "the author"
            } else {
                &seats
            },
            builds: &builds,
        });
        // The pipeline is a batch projection. The train verifies ancestry and
        // any unread Ready comments before admission; show outstanding evidence.
        let (state, why) = if let Some(left) = departure.filter(|_| car.is_none()) {
            let barrier = left
                .contaminated_ahead
                .iter()
                .find(|sha| read.main.as_ref() != Some(sha))
                .or_else(|| {
                    left.contaminated_head.as_ref().filter(|sha| {
                        left.contaminated_ahead.is_empty() && read.main.as_ref() != Some(sha)
                    })
                });
            if let Some(sha) = barrier {
                (
                    "checking readmission history",
                    Some(clean(
                        &format!(
                            "{}; verify {sha} is on main or absent from the candidate head",
                            left.display_reason()
                        ),
                        REASON_BYTES,
                    )),
                )
            } else if let Some(original) = &left.restore_head {
                (
                    "checking readmission history",
                    Some(clean(
                        &format!(
                            "{}; verify safe history from original head {original} or main",
                            left.display_reason()
                        ),
                        REASON_BYTES,
                    )),
                )
            } else if info.is_some_and(|i| crate::train::missing_carried_ready(i, &train.left)) {
                ("checking standing Ready", Some(left.display_reason()))
            } else {
                (state, why)
            }
        } else {
            (state, why)
        };
        let since = round
            .before
            .get(&(repo.to_string(), pr))
            .filter(|e| e.state == state && e.head == head && e.base == base)
            .map_or_else(|| round.now.clone(), |e| e.since.clone());
        let author = (!authors.is_empty()).then(|| {
            let text = authors
                .iter()
                .map(|(seat, family)| format!("{seat} ({family})"))
                .collect::<Vec<_>>()
                .join(", ");
            clean(&text, 120)
        });
        out.push(Entry {
            repo: repo.to_string(),
            pr,
            position: position + 1,
            car: car.is_some(),
            preference: order[..preferred_len]
                .iter()
                .position(|n| *n == pr)
                .map(|i| i + 1),
            head,
            base,
            tier: tier_of(labels),
            author,
            state: state.into(),
            why,
            receipt,
            bot: info
                .filter(|_| !s.review_bot.is_empty())
                .map(|i| i.row.bot.as_str().to_string()),
            builds,
            since,
            ready: since_ready.map(utc_stamp),
            gate: seen.map(|s| s.line.clone()),
        });
    }
    Ok(out)
}

/// The `# pipeline` and `# car` lines of the table this round writes in place of
/// `table`, from the round's read; none without a repository with a train.
pub(crate) async fn lines(
    bus: &Bus,
    s: &Settings,
    infos: &[PrInfo],
    batch: &Value,
    table: &str,
) -> Result<String> {
    if !s.repos.iter().any(|r| s.train_allowed(r)) {
        return Ok(String::new());
    }
    let round = Round {
        s,
        infos,
        trees: bus.trees().await?,
        receipts: crate::gate::all_receipts(bus, s).await?,
        before: previous(table),
        now: utc_now_stamp(),
    };
    let mut out = format!("{READ_LINE}{}\n", round.now);
    for (index, repo) in s.repos.iter().enumerate() {
        if !s.train_allowed(repo) {
            continue;
        }
        let entries = match repo_entries(bus, &round, repo, &read_of(batch, index)).await {
            Ok(entries) => entries,
            Err(Error::Invalid(_)) => {
                tracing::warn!("invalid train state or order for {repo}: no pipeline");
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in entries {
            let json = serde_json::to_string(&entry)
                .map_err(|_| Error::Invalid("cannot encode a pipeline entry".into()))?;
            out.push_str(&format!("{CAR_LINE}{json}\n"));
        }
    }
    Ok(out)
}

/// The train's own console view of `repo`: the same rows as the `# car` lines, made from
/// `infos` and the hub's state. `before` is the view the last pass published, whose
/// rows keep their `since`; no GitHub call is made. A caller holds the landing lock.
pub(crate) async fn repo_view(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    infos: &[PrInfo],
    main: Option<String>,
    labels: BTreeMap<u64, Vec<String>>,
    before: Option<&View>,
) -> Result<View> {
    let round = Round {
        s,
        infos,
        trees: bus.trees().await?,
        receipts: crate::gate::all_receipts(bus, s).await?,
        before: before.map_or_else(BTreeMap::new, |view| {
            view.rows
                .iter()
                .map(|e| ((e.repo.clone(), e.pr), e.clone()))
                .collect()
        }),
        now: utc_now_stamp(),
    };
    Ok(View {
        rows: repo_entries(bus, &round, repo, &Read { main, labels }).await?,
    })
}

#[cfg(test)]
#[path = "tests/pipeline.rs"]
mod tests;
