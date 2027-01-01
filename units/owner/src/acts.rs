//! How each act of the deputy has done by its own cards (design/v3/9-chat.md, "How it becomes
//! the operator"): `doc.owner.acts`, for the page. It is counted from the unit's own records
//! and changes nothing.
//!
//! The proposals of a thread are read at the start, and again once the thread or one of them was
//! written, by whichever instance of the unit ([`crate::kept`]). What the events say of a rule or a roll is known only while they are
//! read, so it is written on the proposal then, also before the act has its end
//! ([`Acts::heard`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use chrono::Duration;
use hgl_ai_kit::{
    Check, HeldDocs, Hub, HubError, Message, Revision,
    clock::{parse_stamp, utc_stamp},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{
    ask::{BACK, ROLLED, ROLLED_BACK},
    gate::{self, PROPOSED, Proposed},
    kept::Records,
    model::{Act, Leave, ProposalState, Thread, check_id, decision_id},
    schema,
    settings::Live,
    store::{self, Error, RULES, Result, THREAD, written},
};

const ACTS: &str = "doc.owner.acts";

/// The rows, in the order of the table of powers.
const ROWS: [Act; 10] = [
    Act::Task,
    Act::Pass,
    Act::Decision,
    Act::Priority,
    Act::Rule,
    Act::Way,
    Act::Again,
    Act::EndRun,
    Act::Land,
    Act::Deploy,
];

/// What is known of an act beyond its proposal: whether it needed its tap, and whether it was
/// taken back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Since {
    /// A change of the rules: whether unit rules takes it without a tap. None: it did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    /// The revision of the rules that has the change, and when it was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    set: Option<Mark>,
    /// The hosts of a roll.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    hosts: BTreeMap<String, Host>,
    /// A hold that came to its end in its time: nobody took it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    over: bool,
    /// The key was changed within the week, and the hub no longer has that revision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsure: bool,
    /// When it was taken back, within a week.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    undone: Option<String>,
}

/// A change by its place: a revision of the rules, or the place of an event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Mark {
    n: u64,
    at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Host {
    /// The version that it had before.
    before: String,
    /// When it got the new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rolled: Option<Mark>,
}

impl Since {
    /// The roll goes to these hosts, each with the version that it has. Once.
    pub(crate) fn goes_to(&mut self, hosts: &BTreeMap<String, String>) {
        if self.hosts.is_empty() {
            let host = |before: &String| Host {
                before: before.clone(),
                rolled: None,
            };
            let hosts = hosts.iter().map(|(name, has)| (name.clone(), host(has)));
            self.hosts = hosts.collect();
        }
    }

    /// This act's own roll came to a host, as the gate finds it while the act is on its way
    /// ([`gate::came`]): a later roll of the same version is another's. One that was put back at once
    /// is in the reason of the act ([`BACK`]).
    pub(crate) fn rolls(&mut self, msg: &Message) {
        let b = &msg.body;
        if msg.env.kind != ROLLED {
            return;
        }
        let host = b["host"].as_str().unwrap_or_default();
        let Some(h) = self.hosts.get_mut(host).filter(|h| h.rolled.is_none()) else {
            return;
        };
        // It can have changed since the request went out.
        if let Some(prior) = b["prior"].as_str().filter(|prior| b["version"] != **prior) {
            h.before = prior.to_owned();
        }
        h.rolled = Some(Mark {
            n: msg.place.seq,
            at: utc_stamp(msg.env.time),
        });
    }

    /// Whether each host of the roll is known to have got it.
    fn all_rolled(&self) -> bool {
        !self.hosts.is_empty() && self.hosts.values().all(|h| h.rolled.is_some())
    }
}

/// Whether `later` is at most a week after `at`.
fn within_a_week(at: &str, later: &str) -> bool {
    let (Some(at), Some(later)) = (parse_stamp(at), parse_stamp(later)) else {
        return false;
    };
    later - at <= Duration::days(7)
}

/// Whether a change of the key `changed` can change what `key` has.
fn touches(changed: &str, key: &str) -> bool {
    let inside = |key: &str, of: &str| {
        key.strip_prefix(of)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    inside(changed, key) || inside(key, changed)
}

/// What an event says that can be of an act.
enum News<'a> {
    Rolled {
        unit: &'a str,
        host: &'a str,
        version: &'a str,
        place: u64,
    },
    RolledBack {
        unit: &'a str,
        host: &'a str,
        version: &'a str,
        prior: &'a str,
    },
    Rules {
        request: Option<&'a str>,
        revision: u64,
        keys: Vec<&'a str>,
        by_rules: bool,
        /// The rules at that revision, where the hub still has it.
        rules: Option<Value>,
    },
}

impl News<'_> {
    /// Write down on `s` what this says of it; `own` is the id of its act, and `at` the time of
    /// the change. The events of one unit come in their order, so the first one after the change
    /// that leaves the earlier value is the one that took it back.
    fn tell(&self, own: &str, at: &str, s: &mut Proposed) {
        let Proposed {
            proposal, since, ..
        } = s;
        if since.undone.is_some() || since.over {
            return;
        }
        let null = Value::Null;
        let body = proposal.request.as_ref().map_or(&null, |r| &r["body"]);
        match self {
            News::Rolled {
                unit,
                host,
                version,
                place,
            } if body["unit"] == **unit => {
                let back = since.hosts.get(*host).is_some_and(|h| {
                    let rolled = h.rolled.as_ref().filter(|rolled| *place > rolled.n);
                    h.before == *version && rolled.is_some_and(|r| within_a_week(&r.at, at))
                });
                if back {
                    since.undone = Some(at.to_owned());
                }
            }
            News::RolledBack {
                unit,
                host,
                version,
                prior,
            } if body["unit"] == **unit && body["version"] == **version => {
                let back = since.hosts.get(*host).is_some_and(|h| {
                    let rolled = h.rolled.as_ref();
                    h.before == *prior && rolled.is_some_and(|r| within_a_week(&r.at, at))
                });
                if back {
                    since.undone = Some(at.to_owned());
                }
            }
            News::Rules {
                request,
                revision,
                keys,
                by_rules,
                rules,
            } => {
                let Some(set) = &since.set else {
                    // A later try has a number behind the id.
                    let rest = request.and_then(|request| request.strip_prefix(own));
                    if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-')) {
                        since.set = Some(Mark {
                            n: *revision,
                            at: at.to_owned(),
                        });
                    }
                    return;
                };
                let key = body["key"].as_str().unwrap_or_default();
                if *revision <= set.n
                    || !within_a_week(&set.at, at)
                    || !keys.iter().any(|changed| touches(changed, key))
                {
                    return;
                }
                if *by_rules && store::is_hold(key) && keys.contains(&key) {
                    // It was there until now, whatever was not known.
                    (since.over, since.unsure) = (true, false);
                    return;
                }
                let before = proposal.shows.as_ref().map_or(&null, |shows| &shows["now"]);
                match rules {
                    // A later one can still tell.
                    None => since.unsure = true,
                    Some(rules) if schema::same(&gate::value_of(rules, key), before) => {
                        since.undone = Some(at.to_owned());
                    }
                    Some(_) => {}
                }
            }
            _ => {}
        }
    }
}

/// What the owner did with a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Taken,
    Declined,
    Replaced,
}

/// When something ended: its time, and the place of its end among those of one second.
type End = (String, u64);

/// A card that has had its word.
#[derive(Debug, Clone)]
struct Card {
    act: Act,
    word: Word,
    end: End,
    /// The issue of a priority that it changed, and whether it had it before.
    issue: Option<(String, bool)>,
    undone: bool,
    /// Something is not known that could speak against an offer.
    unsure: bool,
}

/// The priority of an issue was set or taken off, by a card or not.
#[derive(Debug, Clone)]
struct Move {
    issue: String,
    on: bool,
    end: End,
}

/// What the proposals of one thread give.
#[derive(Debug, Default)]
struct Cards {
    cards: Vec<Card>,
    moves: Vec<Move>,
    /// The rules and the rolls that the owner let through, whose events are listened to.
    tracked: Vec<Proposed>,
    /// The highest revision of what they were read from.
    newest: u64,
}

/// The issue of a write of the priority, and whether it sets it.
fn priority(s: &Proposed) -> Option<(String, bool)> {
    let body = &s.proposal.request.as_ref()?["body"];
    let issue = format!("{}#{}", body["repo"].as_str()?, body["number"].as_u64()?);
    Some((issue, body["op"] == "add_label"))
}

/// Whether unit rules, or this unit for the table of powers, wants a tap for the change `s`
/// whatever the table says. Such a card says nothing of its row.
fn always_a_tap(s: &Proposed) -> bool {
    let body = s.proposal.request.as_ref().map(|r| &r["body"]);
    let key = body.and_then(|body| body["key"].as_str());
    s.proposal.act == Act::Rule
        && (s.since.free == Some(false) || key.is_some_and(|key| gate::section(key) == "powers"))
}

impl Cards {
    /// `all` are the proposals of `t`, each with the place of its end.
    fn of(t: &Thread, all: &[(Proposed, u64)]) -> Self {
        let mut found = Self::default();
        for (s, place) in all {
            let first = &s.proposal;
            let tracked = matches!(first.act, Act::Rule | Act::Way | Act::Deploy);
            if tracked && s.tap.is_some() && !s.button {
                found.tracked.push(s.clone());
            }
            let Some(p) = t.proposal(&first.id).or(s.last.as_ref()) else {
                continue;
            };
            let Some(at) = p.ended_at.clone() else {
                continue;
            };
            let end = (at, *place);
            let moved = priority(s)
                .filter(|_| first.act == Act::Priority && p.state == ProposalState::Done);
            if let Some((issue, on)) = moved.clone() {
                let end = end.clone();
                found.moves.push(Move { issue, on, end });
            }
            // What the table did had no card, and a button is the owner's own.
            if s.button || p.by == Some(Leave::Table) || always_a_tap(s) {
                continue;
            }
            // The unit itself showed the card of a landing again with a new head.
            let shown_again = |(n, _): &(Proposed, u64)| {
                n.replaces.as_ref() == Some(&first.id) && n.event == s.event
            };
            let word = match p.state {
                // Taken as it was, whatever came of the request then.
                ProposalState::Done | ProposalState::Refused if p.by == Some(Leave::Tap) => {
                    Word::Taken
                }
                // The owner ended the wait for its event. It was taken where it had its tap, and
                // else the table let it through.
                ProposalState::Declined if s.dropped.is_some() => match s.tap {
                    Some(_) => Word::Taken,
                    None => continue,
                },
                ProposalState::Declined => Word::Declined,
                ProposalState::Replaced if !all.iter().any(shown_again) => Word::Replaced,
                // The owner gave no word on it.
                _ => continue,
            };
            let struck = || {
                let id = decision_id(&gate::act_id(&t.id, &first.id));
                let struck = t.decision(&id).and_then(|d| d.struck_at.as_deref());
                struck.is_some_and(|struck| within_a_week(&end.0, struck))
            };
            let put_back = || {
                let why = p.reason.as_deref().unwrap_or_default();
                p.state == ProposalState::Refused && why.starts_with(BACK)
            };
            let undone = s.since.undone.is_some()
                || (first.act == Act::Decision && struck())
                || (first.act == Act::Deploy && put_back());
            let unasked =
                first.act == Act::Rule && word == Word::Taken && s.since.free != Some(true);
            // Accepted, and not each host is known to have got it: it can still come.
            let unseen = first.act == Act::Deploy
                && word == Word::Taken
                && p.state != ProposalState::Refused
                && !s.since.all_rolled();
            let issue = moved.and_then(|(issue, on)| {
                let shows = first.shows.as_ref();
                let before = shows.and_then(|shows| shows["now"].as_bool());
                let before = before.unwrap_or(!on);
                (before != on).then_some((issue, before))
            });
            found.cards.push(Card {
                act: first.act,
                word,
                end,
                issue,
                undone,
                unsure: s.since.unsure || unasked || unseen,
            });
        }
        found
    }
}

/// `doc.owner.acts`, from the last `most` cards of each act.
fn measure(threads: &BTreeMap<String, Cards>, most: usize) -> Value {
    let moves: Vec<&Move> = threads.values().flat_map(|t| &t.moves).collect();
    let undone = |card: &Card| match &card.issue {
        _ if card.undone => true,
        Some((issue, before)) => moves.iter().any(|m| {
            let back = m.issue == *issue && m.on == *before && m.end > card.end;
            back && within_a_week(&card.end.0, &m.end.0)
        }),
        None => false,
    };
    let mut rows = Vec::new();
    for act in ROWS {
        let all = threads.values().flat_map(|t| &t.cards);
        let mut cards: Vec<&Card> = all.filter(|c| c.act == act).collect();
        if cards.is_empty() {
            continue;
        }
        cards.sort_by(|a, b| b.end.cmp(&a.end));
        cards.truncate(most);
        let count = |word: Word| cards.iter().filter(|c| c.word == word).count();
        let taken = count(Word::Taken);
        let back = cards.iter().filter(|c| undone(c)).count();
        let sure = cards.iter().all(|c| !c.unsure);
        rows.push(json!({
            "act": act,
            "cards": cards.len(),
            "unchanged": taken,
            "declined": count(Word::Declined),
            "replaced": count(Word::Replaced),
            "undone": back,
            // A way of working always waits for a tap.
            "offer": act != Act::Way && taken == most && back == 0 && sure,
        }));
    }
    json!({ "rows": rows })
}

#[derive(Default)]
struct Held {
    threads: BTreeMap<String, Cards>,
    /// Written since they were read.
    touched: BTreeSet<String>,
    /// The records and the proposals as they were at the last look.
    seen: (HeldDocs, HeldDocs),
    /// Why the document is not up to date.
    late: Option<String>,
}

/// The cards of every thread, in memory, and the task that keeps the document.
pub struct Acts {
    held: Mutex<Held>,
    records: Arc<Records>,
    /// One reads at a time, so that who comes back from [`Acts::catch_up`] has all of it.
    reading: tokio::sync::Mutex<()>,
    new: Notify,
}

impl Acts {
    pub(crate) fn new(records: Arc<Records>) -> Self {
        Self {
            held: Mutex::default(),
            records,
            reading: tokio::sync::Mutex::default(),
            new: Notify::new(),
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The thread `id` was written.
    pub(crate) fn touch(&self, id: &str) {
        self.held().touched.insert(id.to_owned());
        self.wake();
    }

    /// Another instance can have written something.
    pub(crate) fn wake(&self) {
        self.new.notify_one();
    }

    /// Each thread with a proposal that was written since the last look is to be read.
    async fn look(&self, hub: &dyn Hub) -> Result<()> {
        let (mut threads, mut proposals) = self.held().seen.clone();
        let cards = self.records.proposals.news(hub, &mut proposals).await?;
        let written = self.records.threads.news(hub, &mut threads).await?;
        let mut held = self.held();
        let of = cards.iter().filter_map(|key| Some(key.split_once('.')?.0));
        let has_card = |id: &&String| {
            let of = format!("{PROPOSED}{id}.");
            let mut from = proposals.range(of.clone()..);
            held.threads.contains_key(*id)
                || from.next().is_some_and(|(name, _)| name.starts_with(&of))
        };
        let written = written.iter().filter(has_card).map(String::as_str);
        let news: BTreeSet<_> = of
            .chain(written)
            .filter(|id| check_id(id).is_ok())
            .collect();
        let news: Vec<_> = news.into_iter().map(str::to_owned).collect();
        held.touched.extend(news);
        held.seen = (threads, proposals);
        Ok(())
    }

    async fn catch_up(&self, hub: &dyn Hub) -> Result<()> {
        let _one = self.reading.lock().await;
        self.look(hub).await?;
        loop {
            // Taken out before it is read: a write meanwhile puts it back.
            let Some(id) = self.held().touched.pop_first() else {
                return Ok(());
            };
            let read = cards(hub, &id).await;
            let mut held = self.held();
            match read {
                Ok(cards) => {
                    held.threads.insert(id, cards);
                }
                Err(Error::Hub(HubError::Invalid(why))) => {
                    tracing::warn!(thread = id, %why, "the cards of a thread are not counted");
                    held.threads.remove(&id);
                }
                Err(e) => {
                    held.touched.insert(id);
                    return Err(e);
                }
            }
        }
    }

    /// Write down what the event `msg`, whose body its contract accepts, says of the rules and
    /// the rolls that the owner let through, on their way or done.
    pub(crate) async fn heard(&self, hub: &dyn Hub, msg: &Message) -> Result<()> {
        let b = &msg.body;
        let text = |field: &str| b[field].as_str().unwrap_or_default();
        let kind = msg.env.kind.as_str();
        let roll = [ROLLED, ROLLED_BACK].contains(&kind);
        self.catch_up(hub).await?;
        let tracked: Vec<(String, Proposed)> = {
            let held = self.held();
            let all = held.threads.iter();
            let all = all.flat_map(|(id, t)| t.tracked.iter().map(move |s| (id, s)));
            all.filter(|(_, s)| (s.proposal.act == Act::Deploy) == roll)
                .map(|(id, s)| (id.clone(), s.clone()))
                .collect()
        };
        if tracked.is_empty() {
            return Ok(());
        }
        let (unit, host, version) = (text("unit"), text("host"), text("version"));
        let news = match kind {
            ROLLED => News::Rolled {
                unit,
                host,
                version,
                place: msg.place.seq,
            },
            ROLLED_BACK => News::RolledBack {
                unit,
                host,
                version,
                prior: text("prior"),
            },
            _ => {
                let revision = b["revision"].as_u64().unwrap_or_default();
                // Never the rules of now: they do not say what this change made of a key.
                let doc = match tracked.iter().any(|(_, s)| s.since.set.is_some()) {
                    true => hub.doc_get_at(RULES, Revision(revision)).await?,
                    false => None,
                };
                let keys = b["keys"].as_array().into_iter().flatten();
                News::Rules {
                    request: b["request"].as_str(),
                    revision,
                    keys: keys.filter_map(Value::as_str).collect(),
                    by_rules: text("by") == "rules",
                    rules: doc.map(|doc| doc.value),
                }
            }
        };
        let at = match roll {
            true => utc_stamp(msg.env.time),
            false => text("stamp").to_owned(),
        };
        for (thread, s) in tracked {
            let id = &s.proposal.id;
            let own = gate::act_id(&thread, id);
            let mut next = s.clone();
            news.tell(&own, &at, &mut next);
            if next != s {
                gate::mark(hub, &thread, id, |s| news.tell(&own, &at, s)).await?;
            }
        }
        Ok(())
    }

    /// Write the document where it says something else, or is older than what was counted: then an
    /// older count that another instance still holds is not written over it, though the figures are
    /// the same.
    async fn count(&self, hub: &dyn Hub, live: &Live) -> Result<()> {
        loop {
            // It is read before the cards are: where another instance has counted since, and
            // perhaps more, the write below fails, and they are counted again.
            let there = hub.doc_get(ACTS).await?;
            self.catch_up(hub).await?;
            let most = live.effective(hub).await.acts_cards as usize;
            let (value, newest) = {
                let threads = &self.held().threads;
                let newest = threads.values().map(|t| t.newest).max();
                (measure(threads, most), newest.unwrap_or_default())
            };
            let done = match there {
                Some(doc) if doc.value == value && doc.revision.0 > newest => return Ok(()),
                Some(doc) => hub.doc_update(ACTS, value, doc.revision).await,
                None => hub.doc_create(ACTS, value).await,
            };
            if written(done)? {
                return Ok(());
            }
        }
    }

    /// Keep the document for good. What fails is tried again.
    pub(crate) async fn run(&self, hub: &dyn Hub, live: &Live) {
        let clock = hub.clock();
        loop {
            let late = self.count(hub, live).await.err().map(|e| e.to_string());
            if let Some(why) = &late {
                tracing::warn!(%why, "the cards of the acts are not counted");
            }
            let again = late.is_some();
            self.held().late = late;
            let timer = async {
                match again {
                    true => {
                        let wait = live.effective(hub).await.act_wait();
                        clock.until(clock.now() + wait).await;
                    }
                    false => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.new.notified() => {}
                () = timer => {}
            }
        }
    }

    pub(crate) fn check(&self) -> Check {
        match &self.held().late {
            None => Check::ok("acts", "the cards of each act are counted"),
            Some(why) => Check::warn(
                "acts",
                format!("the cards of the acts are not counted: {why}"),
                "it is tried again by itself; ask for health again once the hub answers",
            ),
        }
    }
}

async fn cards(hub: &dyn Hub, id: &str) -> Result<Cards> {
    let names = hub.doc_keys(&format!("{PROPOSED}{id}.")).await?;
    if names.is_empty() {
        return Ok(Cards::default());
    }
    let mut all = Vec::new();
    let mut newest = 0;
    for name in names {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        newest = newest.max(doc.revision.0);
        let s: Proposed = store::decode(doc)?;
        // It is written once, so its revision is its place among all ends.
        let ended = hub.doc_get(&gate::ended_name(id, &s.proposal.id)).await?;
        all.push((s, ended.map_or(0, |doc| doc.revision.0)));
    }
    // After them: a proposal that the record drops meanwhile touches the thread again.
    let record = hub.doc_get(&format!("{THREAD}{id}")).await?;
    let newest = newest.max(record.map_or(newest, |doc| doc.revision.0));
    let thread = store::show_full(hub, id).await?;
    let cards = thread.map_or_else(Cards::default, |t| Cards::of(&t, &all));
    Ok(Cards { newest, ..cards })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(n: usize, act: Act, word: Word) -> Card {
        Card {
            act,
            word,
            end: (format!("202612{:02}T{:02}0000Z", 1 + n / 24, n % 24), 1),
            issue: None,
            undone: false,
            unsure: false,
        }
    }

    fn row(cards: Vec<Card>) -> Value {
        let cards = Cards {
            cards,
            ..Cards::default()
        };
        let value = measure(&BTreeMap::from([("c-00000001".into(), cards)]), 20);
        assert!(schema::accepts("doc.owner.acts.v1", &value), "{value}");
        value["rows"][0].clone()
    }

    fn taken(act: Act, n: usize) -> Vec<Card> {
        (1..=n).map(|n| card(n, act, Word::Taken)).collect()
    }

    #[test]
    fn enough_is_twenty_cards_taken_unchanged() {
        assert_eq!(row(taken(Act::Task, 19))["offer"], false);
        assert_eq!(
            row(taken(Act::Task, 20)),
            json!({ "act": "task", "cards": 20, "unchanged": 20, "declined": 0, "replaced": 0,
                "undone": 0, "offer": true })
        );
        for (word, field) in [(Word::Declined, "declined"), (Word::Replaced, "replaced")] {
            // The oldest is no longer among the last 20.
            let mut cards = taken(Act::Task, 20);
            cards.push(card(0, Act::Task, word));
            assert_eq!(row(cards)["offer"], true);
            let mut cards = taken(Act::Task, 20);
            cards.push(card(21, Act::Task, word));
            let row = row(cards);
            assert_eq!((&row["unchanged"], &row[field]), (&json!(19), &json!(1)));
            assert_eq!((&row["cards"], &row["offer"]), (&json!(20), &json!(false)));
        }
        let mut cards = taken(Act::Task, 20);
        cards[3].undone = true;
        let row = row(cards);
        assert_eq!((&row["unchanged"], &row["undone"]), (&json!(20), &json!(1)));
        assert_eq!(row["offer"], false);
    }

    /// Of one second, the place says which came last.
    #[test]
    fn the_last_cards_of_one_second_go_by_their_place() {
        for (place, offer) in [(0, true), (2, false)] {
            let mut cards = vec![card(1, Act::Task, Word::Taken); 20];
            let mut declined = card(1, Act::Task, Word::Declined);
            declined.end.1 = place;
            cards.insert(0, declined);
            assert_eq!(row(cards)["offer"], offer, "{place}");
        }
    }

    #[test]
    fn what_needs_a_tap_or_is_not_known_is_not_offered() {
        let way = row(taken(Act::Way, 20));
        assert_eq!((&way["cards"], &way["offer"]), (&json!(20), &json!(false)));
        let mut cards = taken(Act::Rule, 20);
        assert_eq!(row(cards.clone())["offer"], true);
        cards[7].unsure = true;
        let row = row(cards);
        assert_eq!(
            (&row["unchanged"], &row["offer"]),
            (&json!(20), &json!(false))
        );
    }

    #[test]
    fn a_week_has_seven_days() {
        let at = "20261201T100000Z";
        for (later, is) in [
            (at, true),
            ("20261207T120000Z", true),
            ("20261208T100000Z", true),
            ("20261208T100001Z", false),
            ("20261209T090000Z", false),
        ] {
            assert_eq!(within_a_week(at, later), is, "{later}");
        }
    }

    #[test]
    fn a_change_touches_what_is_inside_it_and_around_it() {
        for (changed, key, is) in [
            ("fleet", "fleet.open_prs.demo", true),
            ("fleet.open_prs.demo", "fleet", true),
            ("dispatch_hold", "dispatch_hold.1", true),
            ("dispatch_hold.2", "dispatch_hold.1", false),
            ("dispatch_hold.1", "dispatch_hold.12", false),
        ] {
            assert_eq!(touches(changed, key), is, "{changed} {key}");
        }
    }
}
