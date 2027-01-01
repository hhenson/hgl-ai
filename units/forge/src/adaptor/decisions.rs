//! Writes each decision of the owner and each answer on its issue (#3968), so that
//! nothing that decides a matter is only on the hub. The event is saved first, so a forge
//! that is away holds back no other event, and one worker writes, in the hub's order for
//! each issue. One that cannot be written is owed: the health check names it, and a skip
//! ends it as it ends a deferred Ready.
use super::{
    ForgejoForge, Ingress, comments,
    due::{Due, Job, Trouble},
    figures::Source,
    missed::{Missed, Scan, Which, create},
    ready,
};
use crate::fact::digest;
use hgl_ai_kit::{
    Check, Doc, Handled, Hub, HubError, Message, Place, Revision, Time, hub::is_repo,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::OwnedMutexGuard;
use url::Url;

mod text;

pub(super) const DECIDED: &str = "evt.owner.decided";
pub(super) const ANSWER: &str = "evt.owner.answer";
const PREFIX: &str = "doc.forge.recorded.";
/// Which comments a decision has, by its thread and id.
const PLACED: &str = "doc.forge.decided.";
/// How far the events of each kind are saved: a start reads on from there.
const DECISIONS: &str = "doc.forge.decisions";
const ANSWERS: &str = "doc.forge.answers";
use super::rules::RECORD as RULES;
const THREAD: &str = "doc.owner.thread.";
const HUB: &str = "the hub could not be read or written";
const BEHIND: &str = "it waits for an earlier one on the same issue or of the same decision";
const UNSURE: &str = "another comment of the same decision was sent, and the forge does not \
    say yet whether it is there";
const PART: &str = "a later event of the same decision is not on its own issue yet: that one is \
    written or skipped first";

/// `[forge.decided]` of the host file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// What could not be written is tried again after this.
    pub retry_s: u32,
    /// The most characters of one text that a comment quotes.
    pub quoted: usize,
    /// The upper ceiling on `quoted`.
    pub most_quoted: usize,
    /// The most characters of a title, an option line or a sanitized name.
    pub short: usize,
    /// The console, whose `/#thread/<thread>` a comment links to.
    pub console_url: Option<String>,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            retry_s: 30,
            quoted: 4000,
            most_quoted: 20_000,
            short: 400,
            console_url: None,
        }
    }
}

impl Figures {
    pub(super) fn valid(mut self) -> crate::Result<Self> {
        if self.retry_s == 0
            || self.most_quoted == 0
            || self.short == 0
            || !(1..=self.most_quoted).contains(&self.quoted)
        {
            return Err(crate::invalid(format!(
                "a figure of [forge.decided] is 0, or `quoted` is over {}",
                self.most_quoted
            )));
        }
        if let Some(url) = &mut self.console_url {
            let plain = Url::parse(url).ok().filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            });
            let plain = plain.ok_or_else(|| {
                crate::invalid("console_url of [forge.decided] is no plain http(s) address")
            })?;
            *url = plain.as_str().trim_end_matches('/').to_owned();
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Issue {
    repo: String,
    issue: u64,
}

impl Issue {
    fn new(repo: Option<&str>, issue: Option<u64>) -> Option<Self> {
        let repo = repo.filter(|repo| is_repo(repo))?.to_owned();
        let issue = issue.filter(|n| *n > 0)?;
        Some(Self { repo, issue })
    }

    /// `repo#n`.
    fn read(name: &Value) -> Option<Self> {
        let (repo, issue) = name.as_str()?.rsplit_once('#')?;
        Self::new(Some(repo), issue.parse().ok())
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.issue)
    }
}

/// The document of one event.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    place: Place,
    /// When the stream of the place was made: another one counts anew.
    stream: Time,
    /// The whole event. None once it is settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<Value>,
    /// The issues that get the comment, fixed before the first is written, so that a
    /// change of the rules in between makes no second one. Empty: not fixed yet.
    #[serde(default)]
    to: Vec<Issue>,
    /// The id of the decision that an answer makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made: Option<String>,
    settled: bool,
    #[serde(default)]
    skipped: bool,
}

impl Item {
    async fn new(hub: &dyn Hub, msg: &Message, skipped: bool) -> Result<Self, HubError> {
        Ok(Self {
            place: msg.place.clone(),
            stream: hub.stream_state(&msg.env.kind).await?.created,
            message: Some(msg.to_json()),
            to: Vec::new(),
            made: made(hub, msg).await?,
            settled: false,
            skipped,
        })
    }

    fn at(&self) -> At {
        At {
            stream: self.stream,
            seq: self.place.seq,
        }
    }

    /// In the order of the places, as the worker takes what is due at one time.
    fn key(&self, id: &str) -> String {
        let made = self.stream.timestamp_nanos_opt().unwrap_or_default();
        format!("{made:020}.{:020}.{}", self.place.seq, digest(id))
    }

    fn entry(&self) -> Option<Entry> {
        Entry::read(self.message.as_ref()?, self.made.as_deref())
    }
}

/// A place in the order of the events, also where their stream was made again.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct At {
    stream: Time,
    seq: u64,
}

/// Where the newest comment of a decision is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Placed {
    on: Issue,
    /// Of the event that the comment is of.
    at: At,
}

/// A comment that was sent, or was about to be. Its answer can have been lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Begun {
    event: String,
    at: At,
    /// Its own issue, where it holds. The others only have it too.
    first: Issue,
    /// The issues that it was sent to or found on, in any try.
    to: Vec<Issue>,
    /// When it was last sent.
    sent: Time,
    /// Confirmed time of HTTP dispatch, or recovery time when dispatch was uncertain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<Time>,
}

/// The document of a decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    #[serde(flatten)]
    placed: Option<Placed>,
    /// The events after `placed` that may be on an issue all the same. They stay here
    /// whatever becomes of their own documents, as by a skip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    begun: Vec<Begun>,
}

/// [`Known`], as it was read or written last. Only who has the turn has it.
struct Words<'a> {
    hub: &'a dyn Hub,
    name: String,
    revision: Option<Revision>,
    known: Known,
}

impl<'a> Words<'a> {
    async fn read(hub: &'a dyn Hub, decision: &str) -> Result<Self, HubError> {
        let name = format!("{PLACED}{decision}");
        let doc = hub.doc_get(&name).await?;
        Ok(Self {
            hub,
            name,
            revision: doc.as_ref().map(|doc| doc.revision),
            known: doc
                .and_then(|doc| serde_json::from_value(doc.value).ok())
                .unwrap_or_default(),
        })
    }

    async fn save(&mut self, known: Known) -> Result<(), HubError> {
        if known == self.known {
            return Ok(());
        }
        let value = json!(known);
        let saved = match self.revision {
            Some(revision) => self.hub.doc_update(&self.name, value, revision).await,
            None => self.hub.doc_create(&self.name, value).await,
        };
        self.revision = Some(saved?);
        self.known = known;
        Ok(())
    }

    /// Where its newest comment is, and each issue that may have a later one.
    fn on(&self) -> BTreeSet<Issue> {
        let placed = self.known.placed.iter().map(|placed| &placed.on);
        let begun = self.known.begun.iter().flat_map(|begun| &begun.to);
        placed.chain(begun).cloned().collect()
    }

    /// The newest comment, if it is of a later event than this.
    fn later(&self, at: &At) -> Option<&Placed> {
        self.known.placed.as_ref().filter(|p| p.at > *at)
    }

    /// The comment of this event is about to be sent there, or was found there.
    async fn begin(&mut self, of: Of<'_>, on: &Issue, sending: bool) -> Result<(), HubError> {
        let mut known = self.known.clone();
        if known.placed.as_ref().is_some_and(|p| p.at >= *of.at) {
            return Ok(());
        }
        let now = self.hub.clock().now();
        match known.begun.iter_mut().find(|begun| begun.at == *of.at) {
            Some(begun) => {
                if sending {
                    begun.sent = now;
                    begun.dispatched_at = None;
                }
                if !begun.to.contains(on) {
                    begun.to.push(on.clone());
                }
            }
            None => known.begun.push(Begun {
                event: of.event.to_owned(),
                at: of.at.clone(),
                first: of.first.clone(),
                to: vec![on.clone()],
                sent: now,
                dispatched_at: (!sending).then_some(now),
            }),
        }
        self.save(known).await
    }

    /// Records the confirmed HTTP dispatch time, or a recovery anchor when uncertain.
    async fn dispatched(&mut self, at: &At, sent_at: Time) -> Result<(), HubError> {
        let mut known = self.known.clone();
        let Some(begun) = known.begun.iter_mut().find(|begun| begun.at == *at) else {
            return Ok(());
        };
        begun.dispatched_at = Some(sent_at);
        self.save(known).await
    }

    /// The forge has it on its own issue. Only that settles where the decision is: until
    /// then each issue that may have the comment stays in `begun`.
    async fn place(&mut self, on: &Issue, at: &At) -> Result<(), HubError> {
        let mut known = self.known.clone();
        known.begun.retain(|begun| begun.at > *at);
        known.placed = Some(Placed {
            on: on.clone(),
            at: at.clone(),
        });
        self.save(known).await
    }

    /// Whether the forge has this comment there. An error: it does not say yet.
    async fn there(
        &mut self,
        ingress: &Ingress,
        begun: &Begun,
        on: &Issue,
    ) -> Result<bool, String> {
        let settle = chrono::Duration::seconds(ingress.writes.settle_s().into());
        // One with no answer can still arrive for so long, also after the forge has read
        // its answer to this question. So the time before the question counts.
        let read_at = self.hub.clock().now();
        let marker = marker(&begun.event);
        match lacking(ingress, self.hub, on, &marker).await {
            Ok(None) => {
                // The copy can have read the issue before the forge showed the comment.
                ingress.changed(&on.repo, on.issue);
                Ok(true)
            }
            Ok(Some(_)) => {
                // Somebody can have removed its marker since.
                let (at, accepted) = ((on.repo.as_str(), on.issue), &ingress.comments);
                let known = comments::Record::known(self.hub, accepted, at, &marker).await;
                if known.map_err(|_| UNSURE)? {
                    return Ok(true);
                }
                let dispatched_at = self
                    .known
                    .begun
                    .iter()
                    .find(|entry| entry.at == begun.at)
                    .and_then(|entry| entry.dispatched_at);
                let Some(since) = dispatched_at else {
                    // Dispatch time was never persisted (e.g. a stop during a delayed hub save
                    // or HTTP call, or a failed timestamp save): anchor settlement at recovery
                    // so a later check cannot ignore an in-flight comment.
                    let now = self.hub.clock().now();
                    let _ = self.dispatched(&begun.at, now).await;
                    return Err(UNSURE.into());
                };
                if read_at >= since + settle {
                    Ok(false)
                } else {
                    Err(UNSURE.into())
                }
            }
            Err(_) => Err(UNSURE.into()),
        }
    }

    /// Each comment of an earlier event that may be on an issue other than these.
    fn earlier(&self, at: &At, but: &[Issue]) -> Vec<(Begun, Issue)> {
        let begun = self.known.begun.iter().filter(|begun| begun.at < *at);
        let all = begun.flat_map(|begun| begun.to.iter().map(move |on| (begun, on)));
        let others = all.filter(|(_, on)| !but.contains(on));
        others.map(|(b, on)| (b.clone(), on.clone())).collect()
    }

    /// Whether this event is still to be written on all its issues.
    async fn is_open(&self, event: &str) -> Result<bool, String> {
        let doc = self.hub.doc_get(&doc_name(event)).await.map_err(|_| HUB)?;
        let item = doc.and_then(|doc| serde_json::from_value::<Item>(doc.value).ok());
        Ok(item.is_some_and(|item| !item.settled && !item.skipped))
    }

    /// Where the newest comment is, if it is of a later event than this. The forge is asked
    /// for each that may be there and is newer than the newest known one. An error: it
    /// cannot be said yet.
    async fn newest(&mut self, ingress: &Ingress, at: &At) -> Result<Option<Issue>, String> {
        let from = self.later(at).map_or(at, |placed| &placed.at);
        let begun = self.known.begun.iter().filter(|begun| begun.at > *from);
        let mut begun: Vec<Begun> = begun.cloned().collect();
        begun.sort_by(|a, b| b.at.cmp(&a.at));
        for begun in begun {
            let first = &begun.first;
            if begun.to.contains(first) && self.there(ingress, &begun, first).await? {
                let placed = self.place(first, &begun.at).await;
                placed.map_err(|_| HUB)?;
                return Ok(Some(first.clone()));
            }
            let (mut found, mut unsure) = (None, None);
            for issue in begun.to.iter().filter(|issue| *issue != first) {
                match self.there(ingress, &begun, issue).await {
                    Ok(true) => found = found.or(Some(issue)),
                    Ok(false) => (),
                    Err(why) => unsure = Some(why),
                }
            }
            if let Some(issue) = found {
                // Its own issue may still get it. Once it is skipped, this is where it is.
                if self.is_open(&begun.event).await? {
                    return Err(PART.into());
                }
                return Ok(Some(issue.clone()));
            }
            if let Some(why) = unsure {
                return Err(why);
            }
        }
        Ok(self.later(at).map(|placed| placed.on.clone()))
    }
}

/// The event that a comment is of.
#[derive(Clone, Copy)]
struct Of<'a> {
    event: &'a str,
    at: &'a At,
    /// Its own issue.
    first: &'a Issue,
}

/// What is read of an event.
struct Entry {
    id: String,
    kind: String,
    time: Value,
    body: Value,
    stated: Option<Issue>,
    /// The issue that a correction takes it from.
    was: Option<Issue>,
    /// The id of the decision that an answer makes.
    made: Option<String>,
    /// The decision that it makes, corrects or strikes, as a key.
    decision: Option<String>,
}

impl Entry {
    fn read(message: &Value, made: Option<&str>) -> Option<Self> {
        let (env, body) = (&message["env"], &message["body"]);
        let kind = env["kind"].as_str()?;
        let decided = kind == DECIDED;
        let stated = if decided {
            Issue::read(&body["issue"])
        } else {
            let about = &env["about"];
            Issue::new(about["repo"].as_str(), about["issue"].as_u64())
        };
        let (thread, id) = if decided {
            (&body["thread"], body["id"].as_str())
        } else {
            (&body["id"], made)
        };
        Some(Self {
            id: env["id"].as_str()?.to_owned(),
            kind: kind.to_owned(),
            time: env["time"].clone(),
            body: body.clone(),
            stated,
            was: Issue::read(&body["was_issue"]),
            made: made.map(str::to_owned),
            decision: id.map(|id| digest(&(thread, id))),
        })
    }

    fn is_decision(&self) -> bool {
        self.kind == DECIDED
    }

    /// For the log and the health check, with the id that a skip names.
    fn name(&self) -> String {
        let what = if self.is_decision() {
            "decision"
        } else {
            "answer"
        };
        let on = self.stated.as_ref();
        let on = on.map(|issue| format!(" on {issue}")).unwrap_or_default();
        format!("{what}{on} (event {})", self.id)
    }
}

/// In the comment of this event, so that a repeat finds it.
fn marker(event: &str) -> String {
    format!("<!-- forge-owner-{} -->", digest(&event))
}

fn valid(msg: &Message) -> bool {
    let schema = match msg.env.kind.as_str() {
        DECIDED => "evt.owner.decided.v1",
        ANSWER => "evt.owner.answer.v1",
        _ => return false,
    };
    msg.env.v == 1 && msg.env.sender == "owner" && crate::schema::accepts(schema, &msg.body)
}

fn doc_name(id: &str) -> String {
    format!("{PREFIX}{}", digest(&id))
}

/// As unit `owner` derives an id from the message `of`.
fn derived(what: &str, of: &str) -> String {
    hex::encode(&Sha256::digest(format!("{what}:{of}"))[..16])
}

/// The decision that an answer makes. The event does not state it, and a later correction
/// or strike names it. It is read when the event comes, as the thread's record is bounded.
/// Another decision can rest on the same message, so its id must be the answer's too.
async fn made(hub: &dyn Hub, msg: &Message) -> Result<Option<String>, HubError> {
    if msg.env.kind != ANSWER {
        return Ok(None);
    }
    let thread = msg.body["id"].as_str().unwrap_or_default();
    let Some(doc) = hub.doc_get(&format!("{THREAD}{thread}")).await? else {
        return Ok(None);
    };
    let rows = doc.value["decisions"].as_array().into_iter().flatten();
    let mut ids = rows.filter_map(|row| {
        let (id, message) = (row["id"].as_str()?, row["message"].as_str()?);
        let own = derived("event", message) == msg.env.id
            && id.strip_prefix("d-") == Some(&derived("decision", message)[..12]);
        own.then(|| id.to_owned())
    });
    Ok(ids.next())
}

/// One that is not settled.
struct Open {
    /// The name of its document.
    doc: String,
    /// The issues that it is known to go to, without those that have it.
    to: BTreeSet<Issue>,
    /// Those that have it.
    has: BTreeSet<Issue>,
    /// It states no issue, and the rules' one is not fixed yet.
    unstated: bool,
    /// Where its decision has its last comment is not read yet: that issue gets one too.
    unplaced: bool,
    decision: Option<String>,
    /// A try failed, so a skip must be able to end it.
    failed: bool,
    /// It waits for an earlier one.
    behind: bool,
}

/// What is not settled, by its place in the hub's order. A start finds it in the
/// documents again.
pub(super) struct Decisions {
    pub(in crate::adaptor) figures: Source<Figures>,
    due: Due,
    /// A try and an unskip of one decision take turns, by its key, so that neither goes by a
    /// place or an event's document that the other is about to change.
    turns: ready::Turns,
    open: Mutex<BTreeMap<String, Open>>,
    /// The documents that the start could not read.
    unread: Mutex<Vec<String>>,
    decisions: Missed,
    answers: Missed,
}

impl Decisions {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        const RISK: &str = "a decision or an answer among them may not be on its issue";
        Self {
            figures: Source::new(figures, file, |cfg| cfg.decided.clone().valid()),
            due: Due::new("the owner's word is not on its issue"),
            turns: ready::Turns::default(),
            open: Mutex::default(),
            unread: Mutex::default(),
            decisions: Missed::new(DECIDED, DECISIONS, RISK),
            answers: Missed::new(ANSWER, ANSWERS, RISK),
        }
    }

    fn kinds(&self) -> [&Missed; 2] {
        [&self.decisions, &self.answers]
    }

    fn missed(&self, kind: &str) -> &Missed {
        if kind == DECIDED {
            &self.decisions
        } else {
            &self.answers
        }
    }

    fn add(&self, item: &Item, entry: &Entry, now: Time) {
        let key = item.key(&entry.id);
        let mut to: BTreeSet<_> = item.to.iter().cloned().collect();
        to.extend(entry.stated.clone());
        to.extend(entry.was.clone());
        let mut open = self.open.lock().unwrap();
        open.entry(key.clone()).or_insert_with(|| Open {
            doc: doc_name(&entry.id),
            to,
            has: BTreeSet::new(),
            unstated: entry.stated.is_none() && item.to.is_empty(),
            // Also where its issues are saved: an unskip can have written an earlier one on
            // another since, and a start knows that only from the place.
            unplaced: entry.decision.is_some(),
            decision: entry.decision.clone(),
            failed: false,
            behind: false,
        });
        drop(open);
        self.due.add(key, now);
    }

    /// `doc`: the event's document. Without a decision no other event has the same turn, but
    /// a try and an unskip of this one still do.
    async fn turn(&self, decision: Option<&str>, doc: &str) -> OwnedMutexGuard<()> {
        self.turns.of(decision.unwrap_or(doc)).await
    }

    fn change(&self, key: &str, change: impl FnOnce(&mut Open)) {
        if let Some(open) = self.open.lock().unwrap().get_mut(key) {
            change(open);
        }
    }

    /// The issues that it goes to, or may go to.
    fn aim<'a>(&self, key: &str, to: impl Iterator<Item = &'a Issue>) {
        self.change(key, |open| {
            let left = to.filter(|issue| !open.has.contains(*issue));
            open.to = left.cloned().collect();
        });
    }

    /// Whether an earlier one that is like this is not settled.
    fn after(&self, key: &str, like: impl Fn(&Open) -> bool) -> bool {
        let open = self.open.lock().unwrap();
        let mut earlier = open.iter().take_while(|(other, _)| other.as_str() < key);
        earlier.any(|(_, open)| like(open))
    }

    /// Whether an earlier one still goes to this issue. `rule`: where those go that state
    /// no issue. One that is not known to go elsewhere only can go to any.
    fn behind(&self, key: &str, issue: &Issue, rule: Option<&Issue>) -> bool {
        self.after(key, |open| {
            open.unplaced || open.to.contains(issue) || open.unstated && rule == Some(issue)
        })
    }

    /// Its decision has a comment on these issues, or may have one, and on no other.
    fn placed(&self, key: &str, on: BTreeSet<Issue>, now: Time) {
        self.change(key, |open| {
            open.unplaced = false;
            let left = on.difference(&open.has).cloned();
            open.to.extend(left);
        });
        self.wake(key, now);
    }

    /// The last comment of this decision may be on this issue from now on. Its events after
    /// `key` can go there too, and no other may pass them there before their next try, which
    /// reads the place anew.
    fn moved(&self, key: &str, decision: &str, on: &Issue) {
        let mut open = self.open.lock().unwrap();
        let later = open.iter_mut().filter(|(other, _)| other.as_str() > key);
        for (_, open) in later.filter(|(_, open)| open.decision.as_deref() == Some(decision)) {
            if !open.has.contains(on) {
                open.to.insert(on.clone());
            }
        }
    }

    /// This issue has it. The first time, those that waited for that are tried at once.
    /// Not at each try: they would be tried again without a pause.
    fn written(&self, key: &str, issue: &Issue, now: Time) {
        let mut new = false;
        self.change(key, |open| {
            open.to.remove(issue);
            new = open.has.insert(issue.clone());
        });
        if new {
            self.wake(key, now);
        }
    }

    /// It is over, so those that waited for it are tried at once.
    fn over(&self, key: &str, now: Time) {
        self.open.lock().unwrap().remove(key);
        self.wake(key, now);
    }

    /// `by`: this one is not woken itself.
    fn wake(&self, by: &str, now: Time) {
        let mut open = self.open.lock().unwrap();
        let waiting = open
            .iter_mut()
            .filter(|(key, open)| open.behind && *key != by);
        for (key, open) in waiting {
            open.behind = false;
            self.due.add(key.clone(), now);
        }
    }

    /// How far the read of EVT is, while one runs.
    pub fn reading(&self) -> Option<String> {
        self.kinds().into_iter().find_map(Missed::reading)
    }

    pub fn check(&self) -> Check {
        const NAME: &str = "decided";
        let (figures, wrong) = self.figures.now();
        let Figures {
            retry_s,
            quoted,
            most_quoted,
            short,
            console_url,
        } = figures;
        let console = console_url.as_deref().unwrap_or("not set");
        let mut detail = format!(
            "retry_s {retry_s}, quoted {quoted}, most_quoted {most_quoted}, short {short}, \
             console_url {console}"
        );
        let mut fix = None;
        if let Some(((name, why), more)) = self.due.trouble() {
            detail += &format!("; owed: {name}: {why}; {more} more");
            fix = Some(
                "repair what it names, or run `hgl-ai forge override skip ID --reason TEXT` for \
                 the event's ID",
            );
        }
        let unread = self.unread.lock().unwrap();
        if let Some(first) = unread.first() {
            detail += &format!("; {} documents not readable, first {first}", unread.len());
            fix = fix.or(Some("run the version that saved them"));
        }
        let gone = [self.decisions.gone(), self.answers.gone()];
        for gone in gone.into_iter().flatten() {
            detail += &format!("; {gone}");
            fix = fix.or(Some(
                "write by hand what is missing on its issue; the next start clears this",
            ));
        }
        if let Some(wrong) = wrong {
            detail += &format!("; as last read: {wrong}");
            fix = fix.or(Some("correct [forge.decided] in the host file"));
        }
        if console_url.is_none() {
            fix = fix.or(Some(
                "set console_url in [forge.decided]: without it a comment has no link",
            ));
        }
        match fix {
            Some(fix) => Check::warn(NAME, detail, fix),
            None => Check::ok(NAME, detail),
        }
    }
}

pub(super) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    if !valid(msg) {
        return Handled::Refused("invalid decision or answer of the owner".into());
    }
    let done = match ready::leased(hub, msg).await {
        Ok(true) => return unskip(ingress, hub, msg).await,
        Ok(false) => save(ingress, hub, msg, None).await,
        Err(stop) => return stop.into(),
    };
    if done.is_err() {
        return Handled::Stuck("could not save the owner's decision or answer".into());
    }
    let missed = ingress.decisions.missed(&msg.env.kind);
    missed.passed(hub, &msg.place).await;
    Handled::Done
}

// One that comes again changes nothing.
async fn save(
    ingress: &Ingress,
    hub: &dyn Hub,
    msg: &Message,
    scan: Option<&mut Scan<'_>>,
) -> Result<(), HubError> {
    let name = doc_name(&msg.env.id);
    let item = match hub.doc_get(&name).await? {
        Some(doc) => match serde_json::from_value::<Item>(doc.value) {
            Ok(item) if item.settled => return Ok(()),
            Ok(item) => item,
            // The start has told it.
            Err(_) => return Ok(()),
        },
        None => {
            let item = Item::new(hub, msg, false).await?;
            super::recovery::mark(hub, &name).await?;
            create(hub, &name, json!(item)).await?;
            item
        }
    };
    Scan::renew(scan, hub, &name).await?;
    if let Some(entry) = item.entry() {
        ingress.decisions.add(&item, &entry, hub.clock().now());
    }
    Ok(())
}

/// Before the first event: what a stop left, and each event since the last one that was
/// saved. The consumer does not give one that it passed before these kinds were among its
/// filters (#3469).
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    catch_up(ingress, Which::All).await?;
    let hub = ingress.hub.as_ref();
    let decisions = &ingress.decisions;
    for doc in ingress.unfinished(PREFIX).await? {
        let name = doc.name;
        let item = serde_json::from_value::<Item>(doc.value).ok();
        let entry = |item: Item| Some((item.entry()?, item));
        match item.and_then(entry) {
            Some((entry, item)) => decisions.add(&item, &entry, hub.clock().now()),
            None => {
                tracing::warn!(%name, "a decision or an answer of the owner is not readable");
                decisions.unread.lock().unwrap().push(name);
            }
        }
    }
    Ok(())
}

/// Save each event in EVT since the last one of its kind that was saved.
pub(super) async fn catch_up(ingress: &Ingress, which: Which) -> crate::Result<()> {
    let hub = &super::later::ServiceHub::startup(ingress);
    let unread = |error: hgl_ai_kit::HubError| {
        hub.failure(format!(
            "save decisions recovery progress: {}",
            hgl_ai_kit::redact::redact(&error.to_string())
        ))
    };
    for missed in ingress.decisions.kinds() {
        let Some(mut scan) = missed.scan(ingress, which).await? else {
            continue;
        };
        while let Some(msg) = scan.next().await? {
            // One that is not valid is refused when it is delivered.
            if valid(&msg) {
                save(ingress, hub, &msg, Some(&mut scan))
                    .await
                    .map_err(unread)?;
            }
        }
        scan.finish().await.map_err(unread)?;
    }
    Ok(())
}

struct Write<'a>(&'a Ingress);

#[async_trait::async_trait]
impl Job for Write<'_> {
    fn retry_s(&self) -> u32 {
        self.0.decisions.figures.now().0.retry_s
    }

    async fn attempt(&self, key: &str) -> Result<(), Trouble> {
        attempt(self.0, key).await
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    ingress.decisions.due.work(&*clock, &Write(&ingress)).await;
}

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), Trouble> {
    let hub = ingress.hub.as_ref();
    let decisions = &ingress.decisions;
    let known = {
        let open = decisions.open.lock().unwrap();
        open.get(key).map(|open| {
            let decision = open.decision.clone();
            (open.doc.clone(), open.failed, decision, open.unplaced)
        })
    };
    let Some((name, failed, decision, unplaced)) = known else {
        return Ok(());
    };
    let _turn = decisions.turn(decision.as_deref(), &name).await;
    let away = |_| (name.clone(), HUB.to_owned());
    // First, as until this is known it holds back every later one. Where it cannot be read
    // the try fails below, so that a skip can end it.
    let mut unread = false;
    if let Some(decision) = decision.filter(|_| unplaced) {
        match Words::read(hub, &decision).await {
            Ok(words) => decisions.placed(key, words.on(), hub.clock().now()),
            Err(_) => unread = true,
        }
    }
    let Some(doc) = hub.doc_get(&name).await.map_err(away)? else {
        tracing::warn!(%name, "the document of a decision or an answer is gone: it is not written");
        decisions.over(key, hub.clock().now());
        return Ok(());
    };
    let broken = || (name.clone(), "its document is not readable".to_owned());
    let mut item: Item = serde_json::from_value(doc.value.clone()).map_err(|_| broken())?;
    if item.settled {
        // An unskip wrote it.
        decisions.over(key, hub.clock().now());
        return Ok(());
    }
    let message = item.message.clone().ok_or_else(broken)?;
    let entry = item.entry().ok_or_else(broken)?;
    let trouble = |why: String| (entry.name(), why);
    let place = item.place.clone();
    let hold = || {
        let (place, message) = (place.clone(), message.clone());
        ready::Held::of(hub, &entry.id, place, message, "it is tried again")
    };
    // One that failed before can have been skipped since, also before a restart.
    let there = hub.doc_get(&ready::held_key(&entry.id)).await;
    let there = there.map_err(|_| trouble(HUB.into()))?.is_some();
    let mut held = if there {
        match hold().await {
            Ok(Some(held)) => Some(held),
            Ok(None) => {
                item.skipped = true;
                let settled = settle(hub, &name, item, &doc).await;
                settled.map_err(|why| trouble(why.into()))?;
                tracing::warn!(event=%entry.id, "a decision or an answer was skipped: it is not known to be on its issue");
                decisions.over(key, hub.clock().now());
                return Ok(());
            }
            Err(stop) => return Err(trouble(stop.why())),
        }
    } else if failed {
        // Until the hub has settled the delivery there is none, and nothing to skip.
        hold().await.ok().flatten()
    } else {
        None
    };
    let outcome = if unread {
        Err(HUB.to_owned())
    } else {
        let held = held.as_mut();
        record(ingress, hub, &mut item, &entry, Some(key), held, doc).await
    };
    match outcome {
        Ok(()) => {
            decisions.over(key, hub.clock().now());
            Ok(())
        }
        Err(why) => {
            if why == BEHIND {
                decisions.change(key, |open| open.behind = true);
            } else {
                decisions.change(key, |open| open.failed = true);
                // From here a skip can end it. The hub may not have settled the delivery
                // yet: then the next try does this.
                if held.is_none() {
                    held = hold().await.ok().flatten();
                }
                if let Some(held) = &mut held {
                    held.waits(&why).await;
                }
            }
            Err(trouble(why))
        }
    }
}

/// The operator gives one again that a skip ended. The kit waits for the outcome, so it
/// is written here, whatever else waits. Only a try of the same decision goes first.
async fn unskip(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    let away = || Handled::Stuck(HUB.into());
    let name = doc_name(&msg.env.id);
    let doc = match hub.doc_get(&name).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            let Ok(new) = Item::new(hub, msg, true).await else {
                return away();
            };
            if super::recovery::mark(hub, &name).await.is_err()
                || hub.doc_create(&name, json!(new)).await.is_err()
            {
                return away();
            }
            match hub.doc_get(&name).await {
                Ok(Some(doc)) => doc,
                _ => return away(),
            }
        }
        Err(_) => return away(),
    };
    let unreadable = || Handled::Stuck("its document is not readable".into());
    let Ok(item) = serde_json::from_value::<Item>(doc.value) else {
        return unreadable();
    };
    let Some(entry) = Entry::read(&msg.to_json(), item.made.as_deref()) else {
        return Handled::Refused("invalid decision or answer of the owner".into());
    };
    let _turn = ingress
        .decisions
        .turn(entry.decision.as_deref(), &name)
        .await;
    // The try that had the turn can have changed it.
    let Ok(Some(doc)) = hub.doc_get(&name).await else {
        return away();
    };
    let Ok(mut item) = serde_json::from_value::<Item>(doc.value.clone()) else {
        return unreadable();
    };
    if item.settled && !item.skipped {
        return Handled::Done;
    }
    match record(ingress, hub, &mut item, &entry, None, None, doc).await {
        Ok(()) => Handled::Done,
        Err(why) => Handled::Stuck(why),
    }
}

/// Write it on each of its issues that does not have it, and settle it. An issue that
/// cannot be written keeps it owed, and holds back no other. `key`: its place in the
/// queue, if it is there.
async fn record(
    ingress: &Ingress,
    hub: &dyn Hub,
    item: &mut Item,
    entry: &Entry,
    key: Option<&str>,
    mut held: Option<&mut ready::Held<'_>>,
    mut doc: Doc,
) -> Result<(), String> {
    let away = |_: HubError| HUB.to_owned();
    let decisions = &ingress.decisions;
    let rule = rule(hub).await?;
    let at = item.at();
    let mut words = match &entry.decision {
        Some(decision) => Some(Words::read(hub, decision).await.map_err(away)?),
        None => None,
    };
    let fixed = !item.to.is_empty();
    let placed = words.as_ref().and_then(|words| words.known.placed.as_ref());
    // An unskip can write one after a later one of its decision.
    let before = placed.filter(|placed| placed.at <= at).map(|p| &p.on);
    if !fixed {
        item.to = targets(entry, rule.as_ref(), before)?;
    } else if let Some(on) = before
        && !item.to.contains(on)
    {
        // An unskip wrote an earlier one there after the issues of this one were fixed.
        item.to.push(on.clone());
    }
    // An earlier one can be on an issue that nothing names, as its answer was lost. An
    // unskip can have sent it after the issues of this one were fixed.
    let earlier = words.as_ref().map(|words| words.earlier(&at, &item.to));
    let earlier = earlier.unwrap_or_default();
    // Where v3 only follows, nothing is written and nothing is owed.
    let followed = ingress.rows.followed();
    if let Some(key) = key {
        // Before anything can fail, so that no later one comes first on any of them.
        let may = item.to.iter().chain(earlier.iter().map(|(_, on)| on));
        let may = may.filter(|issue| !followed.has(&issue.repo));
        decisions.aim(key, may);
        let same = |open: &Open| open.decision.is_some() && open.decision == entry.decision;
        if decisions.after(key, same) {
            return Err(BEHIND.into());
        }
    }
    if let Some(words) = &mut words {
        let mut unsure = Vec::new();
        for (begun, on) in &earlier {
            if item.to.contains(on) {
                continue;
            }
            match words.there(ingress, begun, on).await {
                Ok(true) => item.to.push(on.clone()),
                Ok(false) => (),
                Err(why) => unsure.push((on, why)),
            }
        }
        // Another one can have been found there.
        let mut unsure = unsure.into_iter();
        if let Some((_, why)) = unsure.find(|(on, _)| !item.to.contains(on)) {
            return Err(why);
        }
    }
    let all = item.to.iter().cloned();
    let (unwritten, to): (Vec<_>, Vec<_>) = all.partition(|issue| followed.has(&issue.repo));
    if let Some(key) = key {
        decisions.aim(key, to.iter());
    }
    let mut later = None;
    if let Some(words) = &mut words {
        later = words.newest(ingress, &at).await?;
    }
    let marker = marker(&entry.id);
    let mut owed = None;
    let mut waits = false;
    let mut free = Vec::new();
    for issue in &to {
        if key.is_some_and(|key| decisions.behind(key, issue, rule.as_ref())) {
            waits = true;
            continue;
        }
        match sendable(ingress, hub, issue, &marker).await {
            Ok(lacks) => free.push((issue, lacks)),
            Err(why) => {
                owed.get_or_insert(why);
            }
        }
    }
    let left = |owed: Option<String>| owed.or_else(|| waits.then(|| BEHIND.to_owned()));
    // A rule that names an issue which is not there can still be put right, so until that
    // issue can be written nothing is fixed.
    let first = free.first().map(|(issue, _)| *issue);
    let sure = fixed || entry.stated.is_some() || first == to.first();
    if !to.is_empty() && (free.is_empty() || !sure) {
        return Err(left(owed).unwrap_or_else(|| HUB.into()));
    }
    let value = json!(item);
    if doc.value != value {
        let saved = hub.doc_update(&doc.name, value.clone(), doc.revision);
        doc.revision = saved.await.map_err(away)?;
        doc.value = value;
    }
    if let Some(key) = key {
        decisions.change(key, |open| open.unstated = false);
    }
    let thread = if entry.is_decision() {
        &entry.body["thread"]
    } else {
        &entry.body["id"]
    };
    let thread = format!("{THREAD}{}", thread.as_str().unwrap_or_default());
    let thread = hub.doc_get(&thread).await.map_err(away)?;
    let thread = thread.map(|doc| doc.value);
    let (figures, _) = decisions.figures.now();
    let text = text::comment(
        entry,
        thread.as_ref(),
        &item.to,
        &unwritten,
        later.as_ref(),
        &figures,
    );
    let text = format!("{text}\n\n{marker}");
    let noted = later.is_some();
    // Also from an unskip, which has no place in the queue.
    let own = item.key(&entry.id);
    for (issue, lacks) in free {
        // Before the first write: a newer one must not pass while its answer is awaited, or
        // after it is lost. No later one of the decision is tried meanwhile: see `turns`.
        if !noted && let Some(decision) = &entry.decision {
            decisions.moved(&own, decision, issue);
        }
        let primary = to.first().unwrap_or(issue);
        let of = Of {
            event: &entry.id,
            at: &at,
            first: primary,
        };
        let mut words = words.as_mut().filter(|_| !noted);
        match lacks {
            Some((lacks, sending)) => {
                let words = words.as_deref_mut().map(|words| (words, of));
                match post(ingress, &lacks, sending, &text, held.as_deref_mut(), words).await {
                    Ok(()) => (),
                    Err(Failed::Forge(why)) => {
                        owed.get_or_insert(why);
                        continue;
                    }
                    Err(Failed::Hub(why)) => return Err(why),
                }
            }
            None => {
                // An earlier try wrote it, and its answer can have come before the comment.
                ingress.changed(&issue.repo, issue.issue);
                if let Some(words) = &mut words {
                    words.begin(of, issue, false).await.map_err(away)?;
                }
            }
        }
        // At once, as a skip can end it before the others have it.
        if let Some(words) = words
            && issue == primary
        {
            words.place(issue, &at).await.map_err(away)?;
        }
        if let Some(key) = key {
            decisions.written(key, issue, hub.clock().now());
        }
    }
    if let Some(why) = left(owed) {
        return Err(why);
    }
    if let Some(held) = held {
        held.past().await.map_err(ready::Stop::why)?;
    }
    item.skipped = false;
    let name = doc.name.clone();
    settle(hub, &name, item.clone(), &doc).await?;
    Ok(())
}

async fn settle(hub: &dyn Hub, name: &str, item: Item, doc: &Doc) -> Result<(), &'static str> {
    let settled = Item {
        message: None,
        settled: true,
        ..item
    };
    let ticket = super::recovery::ticket(hub, name).await.map_err(|_| HUB)?;
    hub.doc_update(name, json!(settled), doc.revision)
        .await
        .map_err(|_| HUB)?;
    super::recovery::clear(hub, name, ticket).await;
    Ok(())
}

/// The issue that the rules name for a decision that states none.
async fn rule(hub: &dyn Hub) -> Result<Option<Issue>, String> {
    let rules = hub.doc_get(RULES).await.map_err(|_| HUB)?;
    Ok(rules.and_then(|doc| {
        let row = &doc.value["deputy"]["decisions_issue"];
        Issue::new(row["repo"].as_str(), row["issue"].as_u64())
    }))
}

/// First the issue that it is about, then each other one that has the decision already.
/// `placed`: where its last comment is. A correction can give an issue to one that had
/// none, and the rule can have changed: the event does not say either.
fn targets(
    entry: &Entry,
    rule: Option<&Issue>,
    placed: Option<&Issue>,
) -> Result<Vec<Issue>, String> {
    let own = entry.stated.as_ref().or(rule).cloned();
    let own =
        own.ok_or("it states no issue, and deputy.decisions_issue of the rules is not set")?;
    let mut to = vec![own];
    for other in [entry.was.as_ref(), placed].into_iter().flatten() {
        if !to.contains(other) {
            to.push(other.clone());
        }
    }
    Ok(to)
}

/// An issue that has no comment of the event yet.
struct Lacks<'a> {
    issue: &'a Issue,
    repo: &'a ForgejoForge,
    /// Its comments.
    path: String,
}

/// One that is found is confirmed, so it is not sent again if it is removed later.
async fn lacking<'a>(
    ingress: &'a Ingress,
    hub: &dyn Hub,
    issue: &'a Issue,
    marker: &str,
) -> Result<Option<Lacks<'a>>, String> {
    let (repo, writer) = forge(ingress, issue)?;
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let path = format!("{api}/issues/{}/comments", issue.issue);
    let rows = repo.list("issue comments", &path).await;
    let rows = rows.map_err(|_| format!("the comments of {issue} could not be read"))?;
    // Only the adaptor's own, and only as the last line: anyone can write the marker, and
    // `req.forge.write` posts the texts of others by the same account. Those end with a
    // marker of their own.
    let last = |body: &str| body.trim_end().lines().next_back() == Some(marker);
    let told = |row: &Value| row["user"]["id"] == writer && row["body"].as_str().is_some_and(last);
    if rows.iter().any(told) {
        let on = (issue.repo.as_str(), issue.issue);
        comments::Record::confirm(hub, &ingress.comments, on, marker).await?;
        return Ok(None);
    }
    Ok(Some(Lacks { issue, repo, path }))
}

/// [`lacking`], and the record by which the comment may be sent now. An error also while an
/// earlier send of it can still arrive.
async fn sendable<'a>(
    ingress: &'a Ingress,
    hub: &'a dyn Hub,
    issue: &'a Issue,
    marker: &str,
) -> Result<Option<(Lacks<'a>, comments::Record<'a>)>, String> {
    let read_at = hub.clock().now();
    let Some(lacks) = lacking(ingress, hub, issue, marker).await? else {
        return Ok(None);
    };
    let on = (issue.repo.as_str(), issue.issue);
    let settle_s = ingress.writes.settle_s();
    let accepted = &ingress.comments;
    let record = comments::Record::missing(hub, accepted, on, marker, read_at, settle_s).await?;
    Ok(record.map(|record| (lacks, record)))
}

enum Failed {
    /// Only this issue does not have it.
    Forge(String),
    /// The hub is away, or a skip came first.
    Hub(String),
}

/// `words`: where the comment of this event is recorded before it is sent.
async fn post(
    ingress: &Ingress,
    lacks: &Lacks<'_>,
    sending: comments::Record<'_>,
    text: &str,
    mut held: Option<&mut ready::Held<'_>>,
    mut words: Option<(&mut Words<'_>, Of<'_>)>,
) -> Result<(), Failed> {
    let Lacks { issue, repo, path } = lacks;
    let what = format!("the comment on {issue}");
    let away = |stop: ready::Stop| Failed::Hub(stop.why());
    if let Some(held) = &mut held {
        // From here a skip waits. An error means that a skip came first: then nothing is
        // sent, and nothing may say that it was.
        held.writing().await.map_err(away)?;
    }
    let before = words.as_ref().map(|(words, _)| words.known.clone());
    if let Some((words, of)) = &mut words {
        let begun = words.begin(*of, issue, true).await;
        begun.map_err(|_| Failed::Hub(HUB.into()))?;
    }
    let sent = sending.send(repo, path, text, &what).await;
    // Also after an error, which can be a lost answer, and before the hub can fail.
    ingress.changed(&issue.repo, issue.issue);
    match sent {
        Ok(at) => {
            if let Some((words, of)) = &mut words
                && *issue != of.first
            {
                let _ = words.dispatched(of.at, at).await;
            }
        }
        // This try leaves no comment that may be there. One of an earlier try still may.
        Err(comments::Failed::Refused(why)) => {
            if let (Some((words, _)), Some(before)) = (&mut words, before) {
                let saved = words.save(before).await;
                saved.map_err(|_| Failed::Hub(HUB.into()))?;
            }
            return Err(Failed::Forge(why));
        }
        Err(comments::Failed::Unsure(why, at)) => {
            if let Some((words, of)) = &mut words {
                let _ = words.dispatched(of.at, at).await;
            }
            return Err(Failed::Forge(why));
        }
        Err(comments::Failed::Hub(why)) => return Err(Failed::Hub(why)),
    }
    match held {
        Some(held) => held.written().await.map_err(away),
        None => Ok(()),
    }
}

fn forge<'a>(ingress: &'a Ingress, issue: &Issue) -> Result<(&'a ForgejoForge, u64), String> {
    // Without a row here the repository is another's to write, as for a Ready.
    let row = ingress.rows.of(&issue.repo);
    let row =
        row.ok_or_else(|| format!("{issue} is in a repository with no [[forge.ready]] row"))?;
    let mut repos = ingress.repos.values();
    let repo = repos.find(|r| r.repo == issue.repo);
    let repo =
        repo.ok_or_else(|| format!("the adaptor was started without the repository of {issue}"))?;
    Ok((repo, row.writer_id))
}

#[cfg(test)]
impl Decisions {
    /// Once the worker has tried all that is due by now.
    pub async fn idle(&self, now: Time) {
        self.due.idle(now).await;
    }
}
