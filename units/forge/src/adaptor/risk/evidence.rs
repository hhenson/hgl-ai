//! What the forge shows of one pull request's risk: which issues it closes,
//! and the labels and the label history of each subject. v2's `closing`,
//! `tier_issue`, `issue_labels` and `label_history`.
use super::{ForgejoForge, Ingress, Target, memory::Memory};
use crate::adaptor::{normalize, receipts, record, review, sync};
use crate::{Error, MAX_JSON, Result, fact, invalid, not_found, resp, sha_at};
use hgl_ai_kit::{Hub, hub::is_repo};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// v2's `IssueRef`: the repository's full name in lower case.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct IssueRef {
    pub full_repo: String,
    pub number: u64,
}

impl IssueRef {
    pub fn new(full_repo: &str, number: u64) -> Self {
        Self {
            full_repo: full_repo.to_ascii_lowercase(),
            number,
        }
    }

    fn api(&self) -> Result<String> {
        match self.full_repo.split_once('/') {
            Some((owner, name)) if is_repo(owner) && is_repo(name) => {
                Ok(format!("repos/{owner}/{name}/issues/{}", self.number))
            }
            _ => Err(invalid("invalid issue repository")),
        }
    }
}

/// Which stay at its head the pull request is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Visit {
    Opened,
    Push(u64),
    Unknown,
}

impl Visit {
    pub fn value(self) -> Value {
        match self {
            Self::Opened => json!({"by":"opened"}),
            Self::Push(id) => json!({"by":"push","push":id}),
            Self::Unknown => json!({"by":"unknown"}),
        }
    }
}

pub(super) struct Evidence {
    /// The contract's `read`, but for its `refresh`.
    pub value: Value,
    pub head: String,
    pub visit: Visit,
    /// Every issue whose change makes this old. None: the set is not known.
    pub subjects: Option<BTreeSet<IssueRef>>,
}

pub(super) enum Seen {
    Read(Box<Evidence>),
    /// The forge says that it is closed or merged.
    Closed,
    /// It moved while it was read, so nothing of this read counts.
    Moved,
    Unreadable(&'static str),
}

// What must be the same at the end of a read as at its start.
#[derive(PartialEq)]
pub(super) struct Stand {
    pub head: String,
    /// The branch and its commit. The repository is the configured one.
    base: [String; 2],
    labels: BTreeSet<String>,
    revision: fact::Revision,
    push: Option<(u64, Option<String>)>,
}

impl Stand {
    /// Whether this is the same stay at the same head, on the same base.
    pub fn stays(&self, now: &Self) -> bool {
        self.head == now.head && self.base == now.base && self.push == now.push
    }
}

const PULL: &str = "the pull request could not be read";

/// The greatest id of any record of a timeline. A later record has a greater one.
fn last_of(rows: &[Value]) -> Option<u64> {
    rows.iter()
        .try_fold(0, |last, row| Some(row["id"].as_u64()?.max(last)))
}

struct Timeline {
    rows: Vec<Value>,
    /// Why it is not whole.
    doubt: Doubt,
    /// A `null` row was passed over. Nothing proves when its record was made.
    gaps: bool,
}

/// None: the forge has no such timeline. `seen` gets each id that any
/// answer showed, also where this fails.
///
/// Forgejo answers `null` in the place of a reference whose comment was
/// deleted, for good. It does so too for a record that it fails to load, and
/// that one can be of a label or a closing reference. So a `null` is passed
/// over only where a second read has it in the same places. The rows of both reads
/// come back.
async fn timeline_opt(
    repo: &ForgejoForge,
    api: &str,
    seen: &mut BTreeSet<u64>,
) -> Result<Option<Timeline>> {
    let nulls = |rows: &[Value]| {
        let rows = rows.iter().enumerate();
        rows.filter(|(_, row)| row.is_null())
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    };
    let Some(mut rows) = repo.timeline_seen(api, seen).await? else {
        return Ok(None);
    };
    let gone = nulls(&rows);
    let mut doubt = None;
    if !gone.is_empty() {
        let again = repo.timeline_seen(api, seen).await;
        let again = again.ok().flatten().unwrap_or_default();
        if nulls(&again) != gone {
            doubt = Some("a record of the history could not be read");
        }
        rows.extend(again);
        rows.retain(|row| !row.is_null());
    }
    Ok(Some(Timeline {
        rows,
        doubt,
        gaps: !gone.is_empty(),
    }))
}

/// As [`timeline_opt`], where one that is not there is an error.
async fn timeline(repo: &ForgejoForge, api: &str, seen: &mut BTreeSet<u64>) -> Result<Timeline> {
    let read = timeline_opt(repo, api, seen).await?;
    read.ok_or_else(|| not_found("issue timeline"))
}

/// What a read of a timeline for another purpose showed of it. The records can be
/// gone when the history itself is read.
#[derive(Default, Clone)]
struct Glimpse {
    /// Every id that an answer showed, also where the read then failed.
    ids: BTreeSet<u64>,
    /// The records of labels.
    labels: Vec<Value>,
    /// The closing lookup read all of it, with no doubt.
    whole: bool,
}

impl Glimpse {
    /// The read ended well, with these rows.
    fn read(&mut self, rows: &[Value]) {
        let labels = rows.iter().filter(|row| row["type"] == "label");
        self.labels = labels.cloned().collect();
    }

    fn tell(&self, owner: &Owner<'_>, who: &IssueRef, memory: &mut Memory) {
        remember(&latest(&self.labels, owner).0, who, memory);
        self.reach(who, memory);
    }

    fn reach(&self, who: &IssueRef, memory: &mut Memory) {
        memory.reach(who, self.ids.last().copied().unwrap_or(0));
    }

    /// Whether it has a record of a label that the earlier one did not have.
    fn adds_to(&self, earlier: &Self) -> bool {
        // Not `earlier.ids`: the read that proves the visit adds to those.
        let id = |row: &Value| row["id"].as_u64();
        let had = earlier.labels.iter().map(id).collect::<BTreeSet<_>>();
        !self.labels.iter().all(|row| had.contains(&id(row)))
    }
}

/// The latest transitions, but for those that clear their label.
fn remember(history: &BTreeMap<String, Transition>, who: &IssueRef, memory: &mut Memory) {
    for t in history.values().filter(|t| !t.clears) {
        if let (Some(label), Some(id)) = (t.row["label"].as_str(), t.row["id"].as_u64()) {
            memory.transition(who, label, id);
        }
    }
}

// Only a whole timeline says how far it goes.
fn reach(read: &Result<Timeline>) -> Option<u64> {
    let whole = read.as_ref().ok().filter(|read| read.doubt.is_none())?;
    last_of(&whole.rows)
}

// One more look at a timeline, after all that was seen on its subject.
async fn order(
    repo: &ForgejoForge,
    owner: &Owner<'_>,
    who: &IssueRef,
    api: &str,
    memory: &mut Memory,
) {
    let mut glimpse = Glimpse::default();
    let read = timeline(repo, api, &mut glimpse.ids).await;
    if let Ok(read) = &read {
        glimpse.read(&read.rows);
    }
    glimpse.tell(owner, who, memory);
    if let Some(last) = reach(&read) {
        memory.place(who, last, 0);
    }
}

/// What one look at the pull request showed, also where it then failed.
#[derive(Default)]
pub(super) struct Look {
    labels: Vec<String>,
    records: Glimpse,
}

impl Look {
    fn see(&self, own: &IssueRef, memory: &mut Memory) {
        self.labels.iter().for_each(|label| memory.see(own, label));
    }

    // For an attempt that ends before it reads the subjects.
    async fn tell(&self, repo: &ForgejoForge, own: &IssueRef, memory: &mut Memory) {
        if !self.records.labels.is_empty() {
            let owner = Owner::read(repo).await;
            self.records.tell(&owner, own, memory);
        } else {
            self.records.reach(own, memory);
        }
    }
}

/// The names of the labels that an issue or pull request row has.
fn shown(row: &Value) -> impl Iterator<Item = &str> {
    let labels = row["labels"].as_array().into_iter().flatten();
    labels.filter_map(|l| label(&l["name"]).ok())
}

// None: it is closed. Not found is no answer to that.
pub(super) async fn stand(
    repo: &ForgejoForge,
    number: u64,
    look: &mut Look,
) -> std::result::Result<Option<(Stand, Value)>, &'static str> {
    let api = repo.repo_api(&repo.repo).map_err(|_| PULL)?;
    let pull = repo
        .get("pull request", &format!("{api}/pulls/{number}"), MAX_JSON)
        .await
        .map_err(|_| PULL)?;
    let full = pull["base"]["repo"]["full_name"].as_str();
    if pull["number"] != number
        || !full.is_some_and(|f| f.eq_ignore_ascii_case(&repo.full(&repo.repo)))
    {
        return Err("the forge answered with another pull request");
    }
    look.labels.extend(shown(&pull).map(str::to_owned));
    match pull["state"].as_str() {
        Some("open") => (),
        Some("closed") => return Ok(None),
        _ => return Err(PULL),
    }
    // After the pull request: a push between the two reads shows here.
    let issue = format!("{api}/issues/{number}");
    let records = repo.timeline_seen(&issue, &mut look.records.ids).await;
    let records = records.ok().flatten().ok_or(PULL)?;
    look.records.read(&records);
    let push = sync::latest_push(&Value::Array(records)).map_err(|_| PULL)?;
    let stand = Stand {
        head: sha_at(&pull, "/head/sha").ok_or(PULL)?.to_owned(),
        base: [
            pull["base"]["ref"].as_str().ok_or(PULL)?.to_owned(),
            sha_at(&pull, "/base/sha").ok_or(PULL)?.to_owned(),
        ],
        labels: shown(&pull).map(str::to_owned).collect(),
        revision: normalize::pull_revision(&pull).map_err(|_| PULL)?,
        push,
    };
    Ok(Some((stand, pull)))
}

pub(super) async fn read(
    ingress: &Ingress,
    repo: &ForgejoForge,
    target: &Target,
    task: Option<u64>,
    references: usize,
    memory: &mut Memory,
) -> Seen {
    let number = target.1;
    let hub = ingress.hub.as_ref();
    let full = repo.full(&repo.repo).to_ascii_lowercase();
    let own = IssueRef::new(&full, number);
    let mut look = Look::default();
    let first = stand(repo, number, &mut look).await;
    look.see(&own, memory);
    let (first, pull) = match first {
        Ok(Some(found)) => found,
        Ok(None) => return Seen::Closed,
        Err(why) => {
            look.tell(repo, &own, memory).await;
            return Seen::Unreadable(why);
        }
    };
    let seen = &mut look.records.ids;
    let Ok(visit) = visit(hub, repo, number, &pull, &first, seen).await else {
        look.tell(repo, &own, memory).await;
        return Seen::Unreadable(super::HUB);
    };
    let mut complete = visit != Visit::Unknown;
    let mut subjects = BTreeSet::from([own.clone()]);
    let mut seen = Vec::new();
    let mut watched = BTreeSet::new();
    let mut led = Vec::new();
    let mut pulls = BTreeSet::new();
    let mut resolve = async |named: IssueRef, may_be_pull: bool| {
        let (value, to, labels) = resolve(repo, &named).await;
        complete &= match value["is"].as_str() {
            Some("issue") => true,
            Some("pull-request") => may_be_pull,
            _ => false,
        };
        // From here an event that shows a label on it is written to the document.
        // One that came earlier in this attempt is remembered here.
        let found = [Some(named.clone()), to.clone()].into_iter().flatten();
        let found = found.collect::<BTreeSet<_>>();
        for (who, label) in ingress.docs.risk.watch(target, &found) {
            seen.push((to.clone().unwrap_or(who), label));
        }
        watched.extend(found);
        if value["is"] == "pull-request" {
            pulls.insert(named.clone());
        }
        if let Some(to) = to {
            subjects.insert(to.clone());
            seen.extend(labels.into_iter().map(|label| (to.clone(), label)));
            led.push((named, to));
        }
        value
    };
    let task = match task {
        Some(issue) => resolve(IssueRef::new(&full, issue), false).await,
        None => Value::Null,
    };
    let mut glimpses = Vec::new();
    let closing = closing(repo, number, &pull, references, &mut glimpses).await;
    let known = closing.is_ok();
    let closing = match closing {
        Ok(refs) => {
            let mut rows = Vec::new();
            for named in refs {
                rows.push(resolve(named, true).await);
            }
            json!({"state":"known","references":rows})
        }
        Err(reason) => unknown(reason),
    };
    complete &= known;
    ingress.docs.risk.came(&watched).await;
    // The timelines that were read for other purposes, each with the reference
    // that it was read by.
    let outside = memory.outside(&subjects);
    let mut showed = BTreeMap::<IssueRef, Vec<(IssueRef, Glimpse)>>::new();
    for (named, closes, glimpse) in glimpses {
        let to = led.iter().find(|(from, _)| *from == named);
        let to = to.map_or(&named, |(_, to)| to).clone();
        // One that closes, or can, and that was not found to be an issue keeps
        // it under its own name. One that is only mentioned is no subject, and
        // neither is a pull request.
        let open = closes != Some(false) && !pulls.contains(&named);
        if subjects.contains(&to) || outside.contains(&to) || open {
            showed.entry(to).or_default().push((named, glimpse));
        }
    }
    let records = std::mem::take(&mut look.records);
    let of_own = showed.entry(own.clone()).or_default();
    of_own.push((own.clone(), records.clone()));
    // What was seen on an issue follows it, also while it is not in the set.
    let mut labelled = BTreeSet::new();
    for who in outside {
        let (_, Some(to), labels) = self::resolve(repo, &who).await else {
            continue;
        };
        if !labels.is_empty() && !subjects.contains(&to) {
            labelled.insert(to.clone());
        }
        seen.extend(labels.into_iter().map(|label| (to.clone(), label)));
        if to != who {
            led.push((who, to));
        }
    }
    memory.moved(&led);
    for (who, label) in seen {
        memory.see(&who, &label);
    }
    let owner = Owner::read(repo).await;
    let mut rows = Vec::new();
    for who in &subjects {
        let showed = showed.remove(who).unwrap_or_default();
        let (value, whole) = subject(repo, &owner, who, &showed, memory).await;
        complete &= whole;
        rows.push(value);
    }
    for (who, glimpses) in &showed {
        for (_, glimpse) in glimpses {
            glimpse.tell(&owner, who, memory);
        }
    }
    // A label that is still there has its order only from a later look.
    for who in &labelled {
        if let Ok(api) = who.api() {
            order(repo, &owner, who, &api, memory).await;
        }
    }
    let mut look = Look::default();
    let last = stand(repo, number, &mut look).await;
    let same = matches!(&last, Ok(Some((last, _))) if *last == first);
    if !same || look.records.adds_to(&records) {
        look.see(&own, memory);
        look.records.tell(&owner, &own, memory);
        return match last {
            Ok(Some(_)) => Seen::Moved,
            Ok(None) => Seen::Closed,
            Err(why) => Seen::Unreadable(why),
        };
    }
    look.records.reach(&own, memory);
    Seen::Read(Box::new(Evidence {
        value: json!({"complete":complete,"full_repo":full,"head":first.head,
            "visit":visit.value(),"revision":first.revision,"task":task,
            "closing":closing,"subjects":rows}),
        head: first.head,
        visit,
        subjects: known.then_some(watched),
    }))
}

// The visit has the number that evt.forge.pr gave it, so it needs both the
// published cursor and the forge's own record. Never a guess. `seen` gets each
// id that the timeline showed.
pub(super) async fn visit(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    number: u64,
    pull: &Value,
    now: &Stand,
    seen: &mut BTreeSet<u64>,
) -> std::result::Result<Visit, axum::http::StatusCode> {
    let Some(published) = record::published(hub, repo, number).await? else {
        return Ok(Visit::Unknown);
    };
    if published.head.as_deref() != Some(&now.head) {
        return Ok(Visit::Unknown);
    }
    // The latest push, where its record names this head.
    let latest = now
        .push
        .as_ref()
        .filter(|(_, target)| target.as_deref() == Some(&now.head))
        .map(|(id, _)| *id);
    let published_push = latest.filter(|id| *id == published.push);
    let progress = match published.progress {
        // A signed push was proved before it was published.
        None => match published_push {
            Some(id) => return Ok(Visit::Push(id)),
            None => sync::Progress::default(),
        },
        Some(was) if was.has_gap() || was.needs_sync => return Ok(Visit::Unknown),
        Some(was) => {
            if let Some((id, updates)) = was.verified_position
                && published_push == Some(id)
                && updates == was.updates
            {
                return Ok(if updates == 0 {
                    Visit::Opened
                } else {
                    Visit::Push(id)
                });
            }
            was
        }
    };
    let position =
        sync::current_position_seen(repo, number, pull, &progress, false, None, seen).await;
    Ok(match position {
        Ok(sync::Position { updates: 0, .. }) => Visit::Opened,
        Ok(sync::Position { push: Some(id), .. }) if latest == Some(id) => Visit::Push(id),
        _ => Visit::Unknown,
    })
}

pub(super) fn unknown(reason: &str) -> Value {
    json!({"state":"unknown","reason":reason})
}

fn full_name(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|full| {
            full.split_once('/')
                .is_some_and(|(owner, name)| is_repo(owner) && is_repo(name))
        })
        .ok_or_else(|| resp("issue", "invalid repository full_name"))
}

// v2's tier_issue, and the identity that the forge answers with, with the
// labels that this read shows.
async fn resolve(repo: &ForgejoForge, named: &IssueRef) -> (Value, Option<IssueRef>, Vec<String>) {
    let answer = async {
        let Some(row) = repo.get_opt("issue", &named.api()?, MAX_JSON).await? else {
            return Ok(None);
        };
        let number = row["number"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| resp("issue", "no number"))?;
        let to = IssueRef::new(full_name(&row["repository"]["full_name"])?, number);
        let pull = !matches!(row.get("pull_request"), None | Some(Value::Null));
        let labels = shown(&row).map(str::to_owned).collect();
        Ok::<_, Error>(Some((to, pull, labels)))
    };
    let reason = match answer.await {
        Ok(Some((to, true, _))) => {
            let value = json!({"named":named,"is":"pull-request","to":to});
            return (value, None, vec![]);
        }
        Ok(Some((to, false, labels))) => {
            let value = json!({"named":named,"is":"issue","to":&to});
            return (value, Some(to), labels);
        }
        Ok(None) => "the forge has no such issue",
        Err(_) => "the issue could not be read",
    };
    let value = json!({"named":named,"is":"unknown","reason":reason});
    (value, None, vec![])
}

// The one account that may clear a risk, for every subject.
pub(super) struct Owner<'a> {
    pub login: &'a str,
    /// None: the forge did not confirm the account.
    pub id: Option<u64>,
}

impl<'a> Owner<'a> {
    pub async fn read(repo: &'a ForgejoForge) -> Self {
        let login = repo.owner.as_str();
        let id = repo
            .get("owner account", &format!("users/{login}"), MAX_JSON)
            .await
            .ok()
            .filter(|row| {
                row["login"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(login))
            })
            .and_then(|row| row["id"].as_u64())
            .filter(|id| *id > 0);
        Self { login, id }
    }
}

async fn names(repo: &ForgejoForge, api: &str) -> Result<Vec<String>> {
    // One read is every label: Forgejo does not page this endpoint.
    let rows = repo
        .get("issue labels", &format!("{api}/labels"), MAX_JSON)
        .await?;
    let mut names = rows
        .as_array()
        .ok_or_else(|| resp("issue labels", "not a list"))?
        .iter()
        .map(|row| label(&row["name"]).map(str::to_owned))
        .collect::<Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn label(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| (1..=255).contains(&s.chars().count()))
        .ok_or_else(|| resp("issue labels", "a label has no name"))
}

struct Transition {
    order: (chrono::DateTime<chrono::FixedOffset>, u64),
    added: bool,
    /// Removed by the owner.
    clears: bool,
    row: Value,
}

// v2's label_history for every label at once, with the latest of each as in
// its risk_high_with_forge. Pages can come in any order. Where a record is not
// readable, what the others say still comes with the reason.
fn latest(
    rows: &[Value],
    owner: &Owner<'_>,
) -> (BTreeMap<String, Transition>, Option<&'static str>) {
    let mut latest = BTreeMap::<String, Transition>::new();
    let mut wrong = None;
    for row in rows {
        match transition(row, owner) {
            Ok(None) => (),
            Ok(Some((name, next, doubt))) => {
                wrong = wrong.or(doubt);
                let key = name.to_ascii_lowercase();
                if latest.get(&key).is_none_or(|t| next.order > t.order) {
                    latest.insert(key, next);
                }
            }
            Err(why) => wrong = Some(why),
        }
    }
    (latest, wrong)
}

type Doubt = Option<&'static str>;

fn transition(
    row: &Value,
    owner: &Owner<'_>,
) -> std::result::Result<Option<(String, Transition, Doubt)>, &'static str> {
    const MALFORMED: &str = "a record of the label history is malformed";
    if row["type"].as_str().ok_or(MALFORMED)? != "label" {
        return Ok(None);
    }
    let name = label(&row["label"]["name"]).map_err(|_| MALFORMED)?;
    let added = match row["body"].as_str() {
        Some("1") => true,
        Some("") => false,
        _ => return Err(MALFORMED),
    };
    let id = row["id"].as_u64().filter(|n| *n > 0).ok_or(MALFORMED)?;
    let date = sync::date(&row["created_at"]).ok_or(MALFORMED)?;
    let at = row["created_at"].as_str().and_then(fact::timestamp);
    let user = &row["user"];
    let mut doubt = None;
    // Forgejo names nobody by a missing user or by one below 1.
    let actor = if user.is_null() || user["id"].as_i64().is_some_and(|id| id < 1) {
        Value::Null
    } else {
        let account = user["id"].as_u64().ok_or(MALFORMED)?;
        let login = user["login"]
            .as_str()
            .filter(|s| record::is_login(s))
            .ok_or(MALFORMED)?;
        let named = login.eq_ignore_ascii_case(owner.login);
        if named && owner.id.is_none() {
            doubt = Some("the owner's account could not be verified");
        }
        json!({"id":account,"login":login,"owner":named && owner.id == Some(account)})
    };
    let next = Transition {
        order: (date, id),
        added,
        clears: !added && actor["owner"] == true,
        row: json!({"label":name,"action":if added {"added"} else {"removed"},
            "id":id,"at":at,"actor":actor}),
    };
    Ok(Some((name.to_owned(), next, doubt)))
}

// Whether all of it is known comes with it. `showed` is what other reads of this
// attempt had of its timeline, each with the reference that it was read by.
async fn subject(
    repo: &ForgejoForge,
    owner: &Owner<'_>,
    who: &IssueRef,
    showed: &[(IssueRef, Glimpse)],
    memory: &mut Memory,
) -> (Value, bool) {
    const LABELS: &str = "the labels could not be read";
    let mut row = json!(who);
    let unread = |mut row: Value| {
        row["labels"] = unknown(LABELS);
        row["transitions"] = unknown(LABELS);
        (row, false)
    };
    let Ok(api) = who.api() else {
        return unread(row);
    };
    let before = names(repo, &api).await;
    for name in before.iter().flatten() {
        memory.see(who, name);
    }
    let mut ids = BTreeSet::new();
    let read = timeline(repo, &api, &mut ids).await;
    let mut bound = 0;
    for (named, glimpse) in showed {
        // A reference that leads here can have led elsewhere a moment before.
        // Then the two timelines have no record in common.
        let has = |row: &Value| {
            row["id"]
                .as_u64()
                .is_some_and(|id| glimpse.ids.contains(&id))
        };
        let other = |rows: &[Value]| named != who && !rows.iter().any(has);
        if read.as_ref().is_ok_and(|read| other(&read.rows)) {
            // Or this read does not show what they have in common. Ids only rise over
            // all timelines, so as a bound they hide no later record of this one. A
            // whole read of another timeline gives no order to what only came along
            // with the reference.
            if glimpse.whole {
                bound = bound.max(glimpse.ids.last().copied().unwrap_or(0));
            } else {
                glimpse.reach(who, memory);
            }
        } else {
            glimpse.tell(owner, who, memory);
        }
    }
    let (history, wrong) = match &read {
        Ok(read) => {
            let (history, wrong) = latest(&read.rows, owner);
            (history, read.doubt.or(wrong))
        }
        Err(_) => (
            BTreeMap::new(),
            Some("a page of the label history could not be read"),
        ),
    };
    let now = names(repo, &api).await;
    let present = now
        .iter()
        .flatten()
        .map(|name| name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    // A passed-over `null` can be a later addition of the label.
    let gaps = read.as_ref().is_ok_and(|read| read.gaps);
    // Every answer of this read came after the first names.
    let most = ids.last().copied().unwrap_or(0);
    let last = reach(&read).map(|last| {
        let last = last.max(most);
        if let (Ok(before), Ok(_), None, false) = (&before, &now, wrong, gaps) {
            for label in before {
                let lower = label.to_ascii_lowercase();
                if let Some(t) = history.get(&lower)
                    && !t.added
                    && !present.contains(&lower)
                {
                    memory.removed_between(who, label, t.order.1, last, bound);
                }
            }
        }
        memory.place(who, last, bound)
    });
    // Even a doubtful or partial read proves an ID was already visible. It cannot
    // place sightings, but the next read must not treat that ID as new.
    memory.reach(who, most.max(bound));
    remember(&history, who, memory);
    for name in now.iter().flatten() {
        memory.see(who, name);
    }
    let Ok(now) = now else {
        return unread(row);
    };
    let disagree = history
        .iter()
        .any(|(name, last)| last.added != present.contains(name));
    let changed = before.ok().as_ref() != Some(&now);
    let wrong = wrong
        .or(changed.then_some("the labels changed while their history was read"))
        .or(disagree.then_some("the labels and their history disagree"));
    row["labels"] = json!({"state":"known","names":now});
    row["transitions"] = match (wrong, last) {
        (None, Some(last)) => json!({"state":"known","last":last,
            "latest":history.into_values().map(|t| t.row).collect::<Vec<_>>()}),
        (why, _) => unknown(why.unwrap_or("a record of the history has no id")),
    };
    if row["transitions"]["state"] == "known"
        && let Err(reason) = memory.accounted(who, &row)
    {
        row["transitions"] = unknown(reason);
    }
    let whole = row["transitions"]["state"] == "known";
    // The labels that stay outstanding were read again after the history, so
    // only one more look at it gives their order.
    if !whole && !now.is_empty() && last.is_some() {
        order(repo, owner, who, &api, memory).await;
    }
    (row, whole)
}

/// Every issue a text could reference in any form Forgejo parses (`#N`, `!N`,
/// `owner/repo#N`, a link to an issue or pull request): a superset of Forgejo's own
/// references, so no reference Forgejo recorded is missed. Forgejo's record decides
/// which of them close.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+))?[#!]([0-9]+)").unwrap());
static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:issues|pulls)/([0-9]+)").unwrap()
});

fn reference_candidates(full_repo: &str, text: &str, out: &mut BTreeSet<IssueRef>) {
    let mut add = |owner: Option<&str>, name: Option<&str>, number: &str| {
        let Ok(number) = number.parse::<u64>() else {
            return;
        };
        let repo = match (owner, name) {
            (Some(o), Some(n)) if is_repo(o) && is_repo(n) => format!("{o}/{n}"),
            _ => full_repo.to_owned(),
        };
        if number != 0 {
            out.insert(IssueRef::new(&repo, number));
        }
    };
    for c in REFERENCE.captures_iter(text) {
        // `owner/repo#N` and, in case the prefix is not a repository, `#N` in this one.
        add(
            c.get(1).map(|m| m.as_str()),
            c.get(2).map(|m| m.as_str()),
            &c[3],
        );
        add(None, None, &c[3]);
    }
    for c in LINK.captures_iter(text) {
        add(Some(&c[1]), Some(&c[2]), &c[3]);
    }
}

/// The last cross-reference action recorded on an issue's timeline by pull request
/// `full_repo#number`: `Some(true)` closes, `Some(false)` reopens, `None` neither.
fn recorded_action(events: &[Value], full_repo: &str, number: u64) -> Result<Option<bool>> {
    let mut last: Option<(u64, bool)> = None;
    for e in events {
        let closes = match e["ref_action"].as_str() {
            Some("closes") => true,
            Some("reopens") => false,
            _ => continue,
        };
        // An actionable reference must name its source; one that cannot be identified
        // may be this pull request's, so it refuses the read.
        let unidentified = || resp("issue timeline", "a closing reference without its source");
        let by = &e["ref_issue"];
        let source = full_name(&by["repository"]["full_name"]).map_err(|_| unidentified())?;
        let source_number = by["number"]
            .as_u64()
            .filter(|n| *n != 0)
            .ok_or_else(unidentified)?;
        if !source.eq_ignore_ascii_case(full_repo) || source_number != number {
            continue;
        }
        let id = e["id"]
            .as_u64()
            .ok_or_else(|| resp("issue timeline", "reference without an id"))?;
        if last.is_none_or(|(prev, _)| id > prev) {
            last = Some((id, closes));
        }
    }
    Ok(last.map(|(_, closes)| closes))
}

// The forge records a closing reference on the issue. One that is not there has none.
// A record that could not be read may be that reference, so it refuses the read.
async fn recorded(
    repo: &ForgejoForge,
    number: u64,
    issue: &IssueRef,
    glimpse: &mut Glimpse,
) -> Result<bool> {
    let read = timeline_opt(repo, &issue.api()?, &mut glimpse.ids).await?;
    let Some(read) = read else {
        return Ok(false);
    };
    glimpse.read(&read.rows);
    if let Some(why) = read.doubt {
        return Err(resp("issue timeline", why));
    }
    glimpse.whole = true;
    let last = recorded_action(&read.rows, &repo.full(&repo.repo), number)?;
    Ok(last == Some(true))
}

/// Whether pull request `number` says that it closes this issue of its repository.
pub(in crate::adaptor) async fn closes(
    repo: &ForgejoForge,
    number: u64,
    issue: u64,
) -> Result<bool> {
    let issue = IssueRef::new(&repo.full(&repo.repo), issue);
    recorded(repo, number, &issue, &mut Glimpse::default()).await
}

// v2's closing: the title, the description, the comments and the code
// comments name the candidates. What the timeline of each showed comes with
// whether it closes. None: that could not be told.
async fn closing(
    repo: &ForgejoForge,
    number: u64,
    pull: &Value,
    references: usize,
    glimpses: &mut Vec<(IssueRef, Option<bool>, Glimpse)>,
) -> std::result::Result<BTreeSet<IssueRef>, &'static str> {
    const TEXTS: &str = "a text that can name a closing issue could not be read";
    let full = repo.full(&repo.repo).to_ascii_lowercase();
    let candidates = async {
        let api = repo.repo_api(&repo.repo)?;
        let mut texts = vec![text(pull, "title")?, text(pull, "body")?];
        for row in repo
            .list("issue comments", &format!("{api}/issues/{number}/comments"))
            .await?
        {
            // The issues that a shown review cites are no references of the forge.
            let body = text(&row, "body")?;
            texts.push(receipts::outside_block(&body).to_owned());
        }
        for row in code_comments(repo, &api, number).await? {
            texts.push(text(&row, "body")?);
        }
        let mut candidates = BTreeSet::new();
        for t in &texts {
            reference_candidates(&full, t, &mut candidates);
        }
        candidates.remove(&IssueRef::new(&full, number));
        Ok::<_, Error>(candidates)
    };
    let candidates = candidates.await.map_err(|_| TEXTS)?;
    if candidates.len() > references {
        return Err("the pull request names more issues than [forge.risk] references");
    }
    let mut out = BTreeSet::new();
    for issue in candidates {
        let mut glimpse = Glimpse::default();
        let closes = recorded(repo, number, &issue, &mut glimpse).await;
        glimpses.push((issue.clone(), closes.as_ref().ok().copied(), glimpse));
        if closes.map_err(|_| "the record of a closing reference could not be read")? {
            out.insert(issue);
        }
    }
    Ok(out)
}

// As v2: null is no text, and a field that is not there was not read.
fn text(row: &Value, field: &str) -> Result<String> {
    match row.get(field) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) => Ok(String::new()),
        _ => Err(resp("linked issues", "a referencing text is malformed")),
    }
}

/// Every code comment of pull request `number`, complete: the comments of each
/// submitted review read and counted, and no comment ID repeated within or
/// across reviews. The text of a draft names nothing yet.
async fn code_comments(repo: &ForgejoForge, api: &str, number: u64) -> Result<Vec<Value>> {
    let what = "review threads";
    let path = format!("{api}/pulls/{number}/reviews");
    let mut ids = BTreeSet::new();
    let mut out = Vec::new();
    for review in review::submitted(repo, &path).await? {
        let id = review["id"]
            .as_u64()
            .ok_or_else(|| resp(what, "review without an id"))?;
        let count = review["comments_count"]
            .as_u64()
            .ok_or_else(|| resp(what, "review without comments_count"))?;
        if count == 0 {
            continue;
        }
        let Value::Array(rows) = repo
            .get(what, &format!("{path}/{id}/comments"), MAX_JSON)
            .await?
        else {
            return Err(resp(what, "missing review comments array"));
        };
        if rows.len() as u64 != count {
            return Err(resp(what, "review comments differ from comments_count"));
        }
        for row in rows {
            let id = row["id"]
                .as_u64()
                .ok_or_else(|| resp(what, "review comment without an id"))?;
            if !ids.insert(id) {
                return Err(resp(what, "a review comment repeats"));
            }
            out.push(row);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_candidates_cover_every_form_forgejo_parses() {
        let refs = |text: &str| {
            let mut out = BTreeSet::new();
            reference_candidates("o/r", text, &mut out);
            out.into_iter().collect::<Vec<_>>()
        };
        assert_eq!(
            refs("closes#1, see !2 and Other/Repo#9: https://forge.test/x/o2/r2/pulls/3"),
            [
                IssueRef::new("o/r", 1),
                IssueRef::new("o/r", 2),
                IssueRef::new("o/r", 9),
                IssueRef::new("o2/r2", 3),
                IssueRef::new("other/repo", 9),
            ]
        );
        // A prefix that is not a repository still yields this repository's number.
        assert_eq!(refs("../x#4"), [IssueRef::new("o/r", 4)]);
        assert!(refs("#0 none here").is_empty());
    }

    #[test]
    fn the_last_recorded_action_from_this_pull_request_decides() {
        let x = |id: u64, action: &str, repo: &str, n: u64| {
            json!({"id": id, "ref_action": action,
                "ref_issue": {"number": n, "repository": {"full_name": repo}}})
        };
        let got = |events: Vec<Value>| recorded_action(&events, "o/r", 7).unwrap();
        assert_eq!(got(vec![x(1, "closes", "O/R", 7)]), Some(true));
        assert_eq!(
            got(vec![x(2, "reopens", "o/r", 7), x(1, "closes", "o/r", 7)]),
            Some(false)
        );
        assert_eq!(
            got(vec![x(1, "closes", "o/r", 8), x(2, "closes", "x/r", 7)]),
            None
        );
        assert_eq!(
            got(vec![x(1, "none", "o/r", 7), x(2, "neutered", "o/r", 7)]),
            None
        );
        // An actionable reference without its source is an error, not someone else's.
        let no_repo = vec![json!({"id": 3, "ref_action": "closes", "ref_issue": {"number": 7}})];
        assert!(recorded_action(&no_repo, "o/r", 7).is_err());
        assert!(recorded_action(&[x(3, "reopens", "o/r", 0)], "o/r", 7).is_err());
        // A mention without an action needs no source.
        assert_eq!(got(vec![json!({"id": 4, "ref_action": "none"})]), None);
        let no_id = vec![json!({"ref_action": "closes",
            "ref_issue": {"number": 7, "repository": {"full_name": "o/r"}}})];
        assert!(recorded_action(&no_id, "o/r", 7).is_err());
    }
}
