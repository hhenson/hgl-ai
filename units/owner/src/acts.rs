//! How each act of the deputy has done by its own cards (design/v3/9-chat.md, "How it becomes
//! the operator"): `doc.owner.acts`, for the page. It is counted from the unit's own records
//! and changes nothing.
//!
//! The proposals of a thread are read at the start, and again once the thread was written
//! ([`crate::index::Noted`]). That a rule or a roll was taken back is known only while its
//! event is read, so it is written on the proposal then ([`Acts::heard`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

use chrono::Duration;
use hgl_ai_kit::{
    Check, Hub, HubError, Message, Revision,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{
    ask::{ROLLED, ROLLED_BACK},
    gate::{self, PROPOSED, Proposed},
    model::{Act, Leave, ProposalState, Thread, check_id, decision_id},
    schema,
    settings::Live,
    store::{self, Error, RULES, Result, written},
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

/// What the owner did with a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Taken,
    Declined,
    Replaced,
}

/// What an act changed, and the value that takes it back.
#[derive(Debug, Clone, PartialEq)]
enum Was {
    /// A key of the rules, its value before, and the revision that has the new one.
    Rule(String, Value, u64),
    /// A unit, and its version before.
    Version(String, String),
    /// An issue, and whether it had the priority before.
    Priority(String, bool),
}

/// A card that has had its word.
#[derive(Debug, Clone)]
struct Card {
    thread: String,
    id: String,
    act: Act,
    word: Word,
    at: String,
    /// The key of the rules that it is for.
    key: Option<String>,
    was: Option<Was>,
    undone: bool,
}

/// The priority of an issue was set or taken off, by a card or not.
#[derive(Debug, Clone)]
struct Move {
    issue: String,
    on: bool,
    at: String,
}

/// What the proposals of one thread give.
#[derive(Debug, Default)]
struct Cards {
    cards: Vec<Card>,
    moves: Vec<Move>,
    /// The keys of which unit rules said that they need a tap.
    told: BTreeSet<String>,
}

/// Whether `later` is not before `at`, and at most a week after it.
fn within_a_week(at: &str, later: &str) -> bool {
    let (Some(at), Some(later)) = (parse_stamp(at), parse_stamp(later)) else {
        return false;
    };
    (Duration::zero()..=Duration::days(7)).contains(&(later - at))
}

/// The issue of a write of the priority, and whether it sets it.
fn priority(s: &Proposed) -> Option<(String, bool)> {
    let body = &s.proposal.request.as_ref()?["body"];
    let issue = format!("{}#{}", body["repo"].as_str()?, body["number"].as_u64()?);
    Some((issue, body["op"] == "add_label"))
}

impl Cards {
    fn of(t: &Thread, all: &[Proposed]) -> Self {
        let mut found = Self::default();
        for s in all {
            let first = &s.proposal;
            let body = first.request.as_ref().map_or(&Value::Null, |r| &r["body"]);
            let key = match first.act {
                Act::Rule | Act::Way => body["key"].as_str().map(str::to_owned),
                _ => None,
            };
            if s.needs_tap {
                found.told.extend(key.clone());
            }
            let Some(p) = t.proposal(&first.id).or(s.last.as_ref()) else {
                continue;
            };
            let Some(at) = p.ended_at.clone() else {
                continue;
            };
            let done = p.state == ProposalState::Done;
            if done
                && first.act == Act::Priority
                && let Some((issue, on)) = priority(s)
            {
                let at = at.clone();
                found.moves.push(Move { issue, on, at });
            }
            // What the table did had no card, and a button is the owner's own.
            if s.button || p.by == Some(Leave::Table) {
                continue;
            }
            // The unit itself showed the card of a landing again with a new head.
            let shown_again =
                |n: &Proposed| n.replaces.as_ref() == Some(&first.id) && n.event == s.event;
            let word = match p.state {
                // Taken as it was, whatever came of the request then.
                ProposalState::Done | ProposalState::Refused if p.by == Some(Leave::Tap) => {
                    Word::Taken
                }
                // It was taken, and the owner ended the wait for its event.
                ProposalState::Declined if s.dropped.is_some() => Word::Taken,
                ProposalState::Declined => Word::Declined,
                ProposalState::Replaced if !all.iter().any(shown_again) => Word::Replaced,
                // The owner gave no word on it.
                _ => continue,
            };
            let struck = || {
                let id = decision_id(&gate::act_id(&t.id, &first.id));
                let struck = t.decision(&id).and_then(|d| d.struck_at.as_deref());
                struck.is_some_and(|struck| within_a_week(&at, struck))
            };
            let undone = s.undone.is_some() || (first.act == Act::Decision && struck());
            let change = p.change.as_ref();
            let change = change.and_then(|id| t.changes.iter().find(|c| c.id == *id));
            let revision = change.and_then(|c| c.revision);
            found.cards.push(Card {
                thread: t.id.clone(),
                id: first.id.clone(),
                act: first.act,
                word,
                was: done.then(|| was(s, key.as_deref(), revision)).flatten(),
                at,
                key,
                undone,
            });
        }
        found
    }
}

/// What takes the act of `s` back, where the records can say that it was: none where it
/// changed nothing.
fn was(s: &Proposed, key: Option<&str>, revision: Option<u64>) -> Option<Was> {
    let shows = s.proposal.shows.as_ref();
    match s.proposal.act {
        Act::Rule | Act::Way => {
            let (now, then) = (&shows?["now"], &shows?["then"]);
            let changed = !schema::same(now, then);
            changed.then_some(Was::Rule(key?.to_owned(), now.clone(), revision?))
        }
        Act::Deploy => {
            let shows = shows?;
            // Where the hosts differed there is no one version to go back to.
            let (unit, now) = (shows["unit"].as_str()?, shows["now"].as_str()?);
            Some(Was::Version(unit.to_owned(), now.to_owned()))
        }
        Act::Priority => {
            let (issue, on) = priority(s)?;
            let before = shows.and_then(|shows| shows["now"].as_bool());
            let before = before.unwrap_or(!on);
            (before != on).then_some(Was::Priority(issue, before))
        }
        _ => None,
    }
}

/// `doc.owner.acts`, from the last `most` cards of each act.
fn measure(threads: &BTreeMap<String, Cards>, most: usize) -> Value {
    let told: BTreeSet<&String> = threads.values().flat_map(|t| &t.told).collect();
    let moves: Vec<&Move> = threads.values().flat_map(|t| &t.moves).collect();
    // Such a card comes whatever the row says, so it says nothing of the row.
    let always = |card: &Card| {
        let key = card.key.as_ref().filter(|_| card.act == Act::Rule);
        key.is_some_and(|key| gate::section(key) == "powers" || told.contains(key))
    };
    let undone = |card: &Card| match &card.was {
        _ if card.undone => true,
        Some(Was::Priority(issue, before)) => moves.iter().any(|m| {
            let back = m.issue == *issue && m.on == *before && m.at > card.at;
            back && within_a_week(&card.at, &m.at)
        }),
        _ => false,
    };
    let mut rows = Vec::new();
    for act in ROWS {
        let all = threads.values().flat_map(|t| &t.cards);
        let mut cards: Vec<&Card> = all.filter(|c| c.act == act && !always(c)).collect();
        if cards.is_empty() {
            continue;
        }
        cards.sort_by(|a, b| (&b.at, &b.thread, &b.id).cmp(&(&a.at, &a.thread, &a.id)));
        cards.truncate(most);
        let count = |word: Word| cards.iter().filter(|c| c.word == word).count();
        let taken = count(Word::Taken);
        let back = cards.iter().filter(|c| undone(c)).count();
        rows.push(json!({
            "act": act,
            "cards": cards.len(),
            "unchanged": taken,
            "declined": count(Word::Declined),
            "replaced": count(Word::Replaced),
            "undone": back,
            // A way of working always waits for a tap.
            "offer": act != Act::Way && taken == most && back == 0,
        }));
    }
    json!({ "rows": rows })
}

#[derive(Default)]
struct Held {
    threads: BTreeMap<String, Cards>,
    /// Written since they were read.
    touched: BTreeSet<String>,
    /// Why the document is not up to date.
    late: Option<String>,
}

/// The cards of every thread, in memory, and the task that keeps the document.
#[derive(Default)]
pub struct Acts {
    held: Mutex<Held>,
    /// One reads at a time, so that who comes back from [`Acts::catch_up`] has all of it.
    reading: tokio::sync::Mutex<()>,
    new: Notify,
}

impl Acts {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The thread `id` was written.
    pub(crate) fn touch(&self, id: &str) {
        self.held().touched.insert(id.to_owned());
        self.new.notify_one();
    }

    /// Every thread with a proposal is to be read.
    pub(crate) async fn load(&self, hub: &dyn Hub) -> Result<()> {
        let names = hub.doc_keys(PROPOSED).await?;
        let keys = names.iter().filter_map(|name| name.strip_prefix(PROPOSED));
        let threads = keys.filter_map(|key| Some(key.split_once('.')?.0));
        let threads = threads.filter(|id| check_id(id).is_ok());
        self.held().touched.extend(threads.map(str::to_owned));
        Ok(())
    }

    async fn catch_up(&self, hub: &dyn Hub) -> Result<()> {
        let _one = self.reading.lock().await;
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

    /// Mark each card that the event `msg`, whose body its contract accepts, takes back within
    /// a week.
    pub(crate) async fn heard(&self, hub: &dyn Hub, msg: &Message) -> Result<()> {
        let b = &msg.body;
        let text = |field: &str| b[field].as_str().unwrap_or_default();
        let kind = msg.env.kind.as_str();
        let roll = [ROLLED, ROLLED_BACK].contains(&kind);
        // A hold that ends in its time is not taken back by anybody.
        if !roll && b["by"] == "rules" {
            return Ok(());
        }
        self.catch_up(hub).await?;
        let at = match roll {
            true => utc_stamp(msg.env.time),
            false => text("stamp").to_owned(),
        };
        let version = text(if kind == ROLLED { "version" } else { "prior" });
        let keys = b["keys"].as_array().into_iter().flatten();
        let sections: BTreeSet<&str> = keys.filter_map(Value::as_str).map(gate::section).collect();
        let revision = b["revision"].as_u64().unwrap_or_default();
        let about = |card: &&Card| {
            !card.undone
                && within_a_week(&card.at, &at)
                && match &card.was {
                    Some(Was::Rule(key, _, since)) => {
                        !roll && revision > *since && sections.contains(gate::section(key))
                    }
                    Some(Was::Version(unit, before)) => {
                        roll && at > card.at && unit == text("unit") && before == version
                    }
                    _ => false,
                }
        };
        let found: Vec<Card> = {
            let held = self.held();
            let all = held.threads.values().flat_map(|t| &t.cards);
            all.filter(about).cloned().collect()
        };
        if found.is_empty() {
            return Ok(());
        }
        let rules = match roll {
            true => Value::Null,
            // The hub can have dropped that revision.
            false => match hub.doc_get_at(RULES, Revision(revision)).await? {
                Some(doc) => doc.value,
                None => hub
                    .doc_get(RULES)
                    .await?
                    .map(|d| d.value)
                    .unwrap_or_default(),
            },
        };
        for card in found {
            if let Some(Was::Rule(key, before, _)) = &card.was
                && !schema::same(&gate::value_of(&rules, key), before)
            {
                continue;
            }
            let undone = |s: &mut Proposed| s.undone = Some(at.clone());
            gate::mark(hub, &card.thread, &card.id, undone).await?;
        }
        Ok(())
    }

    /// Write the document where it says something else.
    async fn count(&self, hub: &dyn Hub, live: &Live) -> Result<()> {
        self.catch_up(hub).await?;
        let most = live.refresh().acts_cards as usize;
        let value = measure(&self.held().threads, most);
        loop {
            let done = match hub.doc_get(ACTS).await? {
                Some(doc) if doc.value == value => return Ok(()),
                Some(doc) => hub.doc_update(ACTS, value.clone(), doc.revision).await,
                None => hub.doc_create(ACTS, value.clone()).await,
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
                        let wait = live.refresh().act_wait();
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
    for name in names {
        all.extend(store::read::<Proposed>(hub, &name).await?);
    }
    // After them: a proposal that the record drops meanwhile touches the thread again.
    let thread = store::show_full(hub, id).await?;
    Ok(thread.map_or_else(Cards::default, |t| Cards::of(&t, &all)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(n: usize, act: Act, word: Word) -> Card {
        Card {
            thread: "c-00000001".into(),
            id: format!("p-{n:03}"),
            act,
            word,
            at: format!("202612{:02}T{:02}0000Z", 1 + n / 24, n % 24),
            key: None,
            was: None,
            undone: false,
        }
    }

    fn row(cards: Vec<Card>, told: &[&str]) -> Value {
        let cards = Cards {
            cards,
            moves: Vec::new(),
            told: told.iter().map(|key| (*key).to_owned()).collect(),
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
        assert_eq!(row(taken(Act::Task, 19), &[])["offer"], false);
        assert_eq!(
            row(taken(Act::Task, 20), &[]),
            json!({ "act": "task", "cards": 20, "unchanged": 20, "declined": 0, "replaced": 0,
                "undone": 0, "offer": true })
        );
        for (word, field) in [(Word::Declined, "declined"), (Word::Replaced, "replaced")] {
            // The oldest is no longer among the last 20.
            let mut cards = taken(Act::Task, 20);
            cards.push(card(0, Act::Task, word));
            assert_eq!(row(cards, &[])["offer"], true);
            let mut cards = taken(Act::Task, 20);
            cards.push(card(21, Act::Task, word));
            let row = row(cards, &[]);
            assert_eq!((&row["unchanged"], &row[field]), (&json!(19), &json!(1)));
            assert_eq!((&row["cards"], &row["offer"]), (&json!(20), &json!(false)));
        }
        let mut cards = taken(Act::Task, 20);
        cards[3].undone = true;
        let row = row(cards, &[]);
        assert_eq!((&row["unchanged"], &row["undone"]), (&json!(20), &json!(1)));
        assert_eq!(row["offer"], false);
    }

    #[test]
    fn what_always_needs_a_tap_is_never_offered() {
        let way = row(taken(Act::Way, 20), &[]);
        assert_eq!((&way["cards"], &way["offer"]), (&json!(20), &json!(false)));
        let rules = |key: &str| {
            let mut cards = taken(Act::Rule, 20);
            cards[0].key = Some(key.into());
            for card in &mut cards[1..] {
                card.key = Some("tasks_in_hand".into());
            }
            cards
        };
        assert_eq!(row(rules("fleet.open_prs.demo"), &[])["offer"], true);
        let none: &[&str] = &[];
        for (key, told) in [("powers.task", none), ("review", &["review"])] {
            let row = row(rules(key), told);
            assert_eq!((&row["cards"], &row["offer"]), (&json!(19), &json!(false)));
        }
    }

    #[test]
    fn a_week_has_seven_days() {
        let at = "20261201T100000Z";
        for (later, is) in [
            ("20261201T095959Z", false),
            (at, true),
            ("20261207T120000Z", true),
            ("20261208T100000Z", true),
            ("20261208T100001Z", false),
            ("20261209T090000Z", false),
        ] {
            assert_eq!(within_a_week(at, later), is, "{later}");
        }
    }
}
