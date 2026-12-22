//! What the forge shows of one pull request's risk: which issues it closes,
//! and the labels and the label history of each subject. v2's `closing`,
//! `tier_issue`, `issue_labels` and `label_history`.
use super::{ForgejoForge, Ingress, labels};
use crate::adaptor::{normalize, record, sync};
use crate::{Error, MAX_JSON, Result, fact, invalid, resp, sha_at};
use hgl_ai_kit::{Hub, hub::is_repo};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// v2's `IssueRef`: the repository's full name in lower case.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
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
    pub complete: bool,
    pub head: String,
    pub visit: Visit,
    /// Every issue whose change makes this old. None: the set is not known.
    pub subjects: Option<BTreeSet<IssueRef>>,
}

pub(super) enum Seen {
    Read(Box<Evidence>),
    /// Closed, merged or not there.
    Gone,
    /// It moved while it was read, so nothing of this read counts.
    Moved,
    Unreadable(&'static str),
}

// What must be the same at the end of a read as at its start.
#[derive(PartialEq)]
struct Stand {
    head: String,
    base: [Value; 2],
    revision: fact::Revision,
    push: Option<(u64, Option<String>)>,
}

const PULL: &str = "the pull request could not be read";

async fn stand(
    repo: &ForgejoForge,
    number: u64,
) -> std::result::Result<Option<(Stand, Value)>, &'static str> {
    let api = repo.repo_api(&repo.repo).map_err(|_| PULL)?;
    let Some(pull) = repo
        .get_opt("pull request", &format!("{api}/pulls/{number}"), MAX_JSON)
        .await
        .map_err(|_| PULL)?
    else {
        return Ok(None);
    };
    if pull["number"] != number {
        return Err(PULL);
    }
    match pull["state"].as_str() {
        Some("open") => (),
        Some("closed") => return Ok(None),
        _ => return Err(PULL),
    }
    // After the pull request: a push between the two reads shows here.
    let push = sync::latest_push(repo, number).await.map_err(|_| PULL)?;
    let stand = Stand {
        head: sha_at(&pull, "/head/sha").ok_or(PULL)?.to_owned(),
        base: [
            pull["base"]["ref"].clone(),
            pull["base"]["repo"]["full_name"].clone(),
        ],
        revision: normalize::pull_revision(&pull).map_err(|_| PULL)?,
        push,
    };
    Ok(Some((stand, pull)))
}

pub(super) async fn read(
    ingress: &Ingress,
    repo: &ForgejoForge,
    number: u64,
    task: Option<u64>,
    references: usize,
) -> Seen {
    let hub = ingress.hub.as_ref();
    let (first, pull) = match stand(repo, number).await {
        Ok(Some(found)) => found,
        Ok(None) => return Seen::Gone,
        Err(why) => return Seen::Unreadable(why),
    };
    let Ok(visit) = visit(hub, repo, number, &pull, &first).await else {
        return Seen::Unreadable(super::HUB);
    };
    let full = repo.full(&repo.repo).to_ascii_lowercase();
    let mut complete = visit != Visit::Unknown;
    let mut subjects = BTreeSet::from([IssueRef::new(&full, number)]);
    let mut watched = BTreeSet::new();
    let mut resolve = async |named: IssueRef, may_be_pull: bool| {
        let (value, to) = resolve(repo, &named).await;
        complete &= match value["is"].as_str() {
            Some("issue") => true,
            Some("pull-request") => may_be_pull,
            _ => false,
        };
        watched.insert(named);
        if let Some(to) = to {
            watched.insert(to.clone());
            subjects.insert(to);
        }
        value
    };
    let task = match task {
        Some(issue) => resolve(IssueRef::new(&full, issue), false).await,
        None => Value::Null,
    };
    let closing = closing(repo, number, &pull, references).await;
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
    let owner = Owner::read(repo).await;
    let mut rows = Vec::new();
    for who in &subjects {
        match subject(hub, repo, &owner, who).await {
            Ok((value, whole)) => {
                complete &= whole;
                rows.push(value);
            }
            Err(_) => return Seen::Unreadable(super::HUB),
        }
    }
    match stand(repo, number).await {
        Ok(Some((last, _))) if last == first => (),
        Ok(Some(_)) => return Seen::Moved,
        Ok(None) => return Seen::Gone,
        Err(why) => return Seen::Unreadable(why),
    }
    Seen::Read(Box::new(Evidence {
        value: json!({"complete":complete,"full_repo":full,"head":first.head,
            "visit":visit.value(),"revision":first.revision,"task":task,
            "closing":closing,"subjects":rows}),
        complete,
        head: first.head,
        visit,
        subjects: known.then_some(watched),
    }))
}

// The visit has the number that evt.forge.pr gave it, so it needs both the
// published cursor and the forge's own record. Never a guess.
async fn visit(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    number: u64,
    pull: &Value,
    now: &Stand,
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
        Some(seen) if seen.has_gap() || seen.needs_sync => return Ok(Visit::Unknown),
        Some(seen) => {
            if let Some((id, updates)) = seen.verified_position
                && published_push == Some(id)
                && updates == seen.updates
            {
                return Ok(if updates == 0 {
                    Visit::Opened
                } else {
                    Visit::Push(id)
                });
            }
            seen
        }
    };
    Ok(
        match sync::current_position(repo, number, pull, &progress, false, None).await {
            Ok((_, 0)) => Visit::Opened,
            Ok((Some(id), _)) if latest == Some(id) => Visit::Push(id),
            _ => Visit::Unknown,
        },
    )
}

fn unknown(reason: &str) -> Value {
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

// v2's tier_issue, and the identity that the forge answers with.
async fn resolve(repo: &ForgejoForge, named: &IssueRef) -> (Value, Option<IssueRef>) {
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
        Ok::<_, Error>(Some((to, pull)))
    };
    let reason = match answer.await {
        Ok(Some((to, true))) => {
            return (json!({"named":named,"is":"pull-request","to":to}), None);
        }
        Ok(Some((to, false))) => {
            return (json!({"named":named,"is":"issue","to":&to}), Some(to));
        }
        Ok(None) => "the forge has no such issue",
        Err(_) => "the issue could not be read",
    };
    (json!({"named":named,"is":"unknown","reason":reason}), None)
}

// The one account that may clear a risk, for every subject.
struct Owner<'a> {
    login: &'a str,
    id: Option<u64>,
}

impl<'a> Owner<'a> {
    async fn read(repo: &'a ForgejoForge) -> Self {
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
    row: Value,
}

// v2's label_history for every label at once, with the latest of each as in
// its risk_high_with_forge. Pages can come in any order.
fn latest(
    rows: &[Value],
    owner: &Owner<'_>,
) -> std::result::Result<BTreeMap<String, Transition>, &'static str> {
    const MALFORMED: &str = "a record of the label history is malformed";
    let mut latest = BTreeMap::<String, Transition>::new();
    for row in rows {
        let Some(kind) = row["type"].as_str() else {
            return Err(MALFORMED);
        };
        if kind != "label" {
            continue;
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
        // Forgejo names nobody by a missing user or by one below 1.
        let actor = if user.is_null() || user["id"].as_i64().is_some_and(|id| id < 1) {
            Value::Null
        } else {
            let account = user["id"].as_u64().ok_or(MALFORMED)?;
            let login = user["login"]
                .as_str()
                .filter(|s| record::is_login(s))
                .ok_or(MALFORMED)?;
            let verified = if login.eq_ignore_ascii_case(owner.login) {
                owner
                    .id
                    .ok_or("the owner's account could not be verified")?
                    == account
            } else {
                false
            };
            json!({"id":account,"login":login,"owner":verified})
        };
        let next = Transition {
            order: (date, id),
            added,
            row: json!({"label":name,"action":if added {"added"} else {"removed"},
                "id":id,"at":at,"actor":actor}),
        };
        let key = name.to_ascii_lowercase();
        if latest.get(&key).is_none_or(|t| next.order > t.order) {
            latest.insert(key, next);
        }
    }
    Ok(latest)
}

// Err: the hub has no word on what was seen here before.
async fn subject(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    owner: &Owner<'_>,
    who: &IssueRef,
) -> std::result::Result<(Value, bool), hgl_ai_kit::HubError> {
    let read = async {
        let api = who.api()?;
        let before = names(repo, &api).await;
        let rows = repo
            .list("issue timeline", &format!("{api}/timeline"))
            .await;
        Ok::<_, Error>((before, rows, names(repo, &api).await?))
    };
    let mut row = json!(who);
    let Ok((before, rows, now)) = read.await else {
        row["labels"] = unknown("the labels could not be read");
        row["transitions"] = unknown("the labels could not be read");
        return Ok((row, false));
    };
    let present = now
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let history = match rows {
        Ok(rows) => latest(&rows, owner),
        Err(_) => Err("a page of the label history could not be read"),
    };
    let mut seen = present.clone();
    seen.extend(
        before
            .iter()
            .flatten()
            .map(|name| name.to_ascii_lowercase()),
    );
    if let Ok(history) = &history {
        seen.extend(history.keys().cloned());
    }
    let seen = labels::remember(hub, who, seen).await?;
    let history = history.and_then(|history| {
        if before.as_ref().ok() != Some(&now) {
            return Err("the labels changed while their history was read");
        }
        if history
            .iter()
            .any(|(name, last)| last.added != present.contains(name))
        {
            return Err("the labels and their history disagree");
        }
        if seen
            .iter()
            .any(|name| !present.contains(name) && !history.contains_key(name))
        {
            return Err("a label seen here is gone and the history has no record of it");
        }
        Ok(history)
    });
    row["labels"] = json!({"state":"known","names":now});
    let whole = history.is_ok();
    row["transitions"] = match history {
        Ok(history) => json!({"state":"known",
            "latest":history.into_values().map(|t| t.row).collect::<Vec<_>>()}),
        Err(reason) => unknown(reason),
    };
    Ok((row, whole))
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

// v2's closing: the title, the description, the comments and the code
// comments name the candidates.
async fn closing(
    repo: &ForgejoForge,
    number: u64,
    pull: &Value,
    references: usize,
) -> std::result::Result<BTreeSet<IssueRef>, &'static str> {
    const TEXTS: &str = "a text that can name a closing issue could not be read";
    let full = repo.full(&repo.repo).to_ascii_lowercase();
    let candidates = async {
        let api = repo.repo_api(&repo.repo)?;
        let mut texts = vec![text(&pull["title"])?, text(&pull["body"])?];
        for row in repo
            .list("issue comments", &format!("{api}/issues/{number}/comments"))
            .await?
        {
            texts.push(text(&row["body"])?);
        }
        for row in code_comments(repo, &api, number).await? {
            texts.push(text(&row["body"])?);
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
        let closes = async {
            // The forge records a closing reference on the issue. One that is not
            // there has none.
            let path = format!("{}/timeline", issue.api()?);
            match repo.list_opt("issue timeline", &path).await? {
                Some(events) => recorded_action(&events, &full, number),
                None => Ok(None),
            }
        };
        if closes
            .await
            .map_err(|_| "the record of a closing reference could not be read")?
            == Some(true)
        {
            out.insert(issue);
        }
    }
    Ok(out)
}

fn text(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Null => Ok(String::new()),
        _ => Err(resp("linked issues", "a referencing text is malformed")),
    }
}

/// Every code comment of pull request `number`, complete: each review's comments
/// read and counted, and no comment ID repeated within or across reviews.
async fn code_comments(repo: &ForgejoForge, api: &str, number: u64) -> Result<Vec<Value>> {
    let what = "review threads";
    let path = format!("{api}/pulls/{number}/reviews");
    let mut ids = BTreeSet::new();
    let mut out = Vec::new();
    for review in repo.list(what, &path).await? {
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
