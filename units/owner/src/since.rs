//! `hgl-ai thread since`: what the threads say was decided, changed and said since a time or
//! since an earlier list, in short lines (design/v3/9-chat.md, "Two peers, one record"). It
//! is read from the records, since `req.owner.find` has neither the changes nor the
//! proposals.
//!
//! **After an earlier list** no time counts. A time is when something was sent or done, and
//! the unit can write it down later, after a list that ends past it. So each list gives what
//! it read of every thread ([`Given`]), and the next one has all that the records have
//! beside that: nothing twice, and nothing passed over.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Duration;
use hgl_ai_kit::{Hub, clock::utc_stamp, command::Done};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    links::Links,
    model::{Act, Change, Decision, Message, Proposal, Thread, decision_line, signed},
    store, text,
};

/// How far back a list goes that names no time.
const BACK_HOURS: i64 = 24;

/// The largest `next`, encoded: some 30000 threads. Claude Code gives the mod 4 MiB of what
/// a command prints, and the lines of the list are in that too.
pub const MAX_NEXT_BYTES: usize = 3 << 20;

/// Where a list begins.
#[derive(Debug, Clone, PartialEq)]
pub enum Start {
    /// [`BACK_HOURS`] ago.
    Back,
    At(String),
    /// After the list that gave this.
    After(Given),
}

/// What a list has read, for the next one. It is the caller's to keep.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Given {
    /// When it was asked.
    at: String,
    threads: BTreeMap<String, Mark>,
    /// Why some could not be read, so that it is told once.
    unreadable: Vec<String>,
}

impl Given {
    /// It, encoded, or null where it is over `max` bytes. The caller then goes on with the
    /// one before, and is told some things again and misses none.
    fn encoded(&self, max: usize) -> Value {
        let value = json!(self);
        match value.to_string().len() <= max {
            true => value,
            false => Value::Null,
        }
    }
}

/// One thread as a list has read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Mark {
    /// How many messages it had, with those that the record leaves out.
    messages: u64,
    updated_at: String,
    decisions: BTreeSet<String>,
    changes: BTreeSet<String>,
}

impl Mark {
    fn of(t: &Thread) -> Self {
        Self {
            messages: t.older + t.messages.len() as u64,
            updated_at: t.updated_at.clone(),
            decisions: t.decisions.iter().map(|d| d.id.clone()).collect(),
            changes: t.changes.iter().map(|c| c.id.clone()).collect(),
        }
    }
}

/// What of one thread is new.
#[derive(Clone, Copy)]
enum New<'a> {
    /// What has a time from this one on.
    From(&'a str),
    /// What the mark does not have.
    Beside(&'a Mark),
    /// All of it: no list had the thread.
    All,
}

impl New<'_> {
    fn message(self, n: u64, m: &Message) -> bool {
        match self {
            New::From(from) => m.at.as_str() >= from,
            New::Beside(mark) => n >= mark.messages,
            New::All => true,
        }
    }

    fn decision(self, d: &Decision) -> bool {
        match self {
            New::From(from) => d.at.as_str() >= from,
            New::Beside(mark) => !mark.decisions.contains(&d.id),
            New::All => true,
        }
    }

    fn change(self, c: &Change) -> bool {
        match self {
            New::From(from) => c.at.as_str() >= from,
            New::Beside(mark) => !mark.changes.contains(&c.id),
            New::All => true,
        }
    }

    fn begun(self, t: &Thread) -> bool {
        match self {
            New::From(from) => t.created_at.as_str() >= from,
            New::Beside(_) => false,
            New::All => true,
        }
    }

    fn updated(self, t: &Thread) -> bool {
        match self {
            New::From(from) => t.updated_at.as_str() >= from,
            New::Beside(mark) => t.updated_at != mark.updated_at,
            New::All => true,
        }
    }
}

/// The list from `start` on, of at most `most` lines, with a link for each `repo#n` where the
/// address `forge` is known.
pub async fn since(
    hub: &dyn Hub,
    start: &Start,
    most: usize,
    forge: Option<&str>,
) -> store::Result<Done> {
    let now = hub.clock().now();
    let (threads, bad) = store::list(hub).await?;
    let none = Given::default();
    let (from, given) = match start {
        Start::Back => (utc_stamp(now - Duration::hours(BACK_HOURS)), None),
        Start::At(at) => (at.clone(), None),
        Start::After(given) => (given.at.clone(), Some(given)),
    };
    let new = |t: &Thread| -> Vec<(String, String)> {
        let new = match given {
            None => New::From(&from),
            Some(given) => given.threads.get(&t.id).map_or(New::All, New::Beside),
        };
        let links = Links::of(forge, t);
        let news = news(t, new).into_iter();
        news.map(|(at, line)| (at, links.text(&line))).collect()
    };
    // The newest first.
    let mut news: Vec<(String, String)> = threads.iter().flat_map(new).collect();
    news.sort_by(|(a, _), (b, _)| b.cmp(a));
    // These stand before them, so the bound leaves them out last.
    let mut lines = Vec::new();
    let given = given.unwrap_or(&none);
    if let Some(first) = bad.first().filter(|_| bad != given.unreadable) {
        let first = decision_line(first);
        lines.push(format!(
            "threads that cannot be read: {}, the first: {first}",
            bad.len()
        ));
    }
    lines.extend(threads.iter().flat_map(|t| {
        let links = Links::of(forge, t);
        cards(t).map(move |line| links.text(&line))
    }));

    let now = utc_stamp(now);
    let first = lines.len();
    let more = (first + news.len()).saturating_sub(most);
    let rest = (more > 0).then(|| {
        // The time that the oldest line left out has, so that a list from there has them all.
        let from = match news.len() > most.saturating_sub(first) {
            true => news.last().map_or(&now, |(at, _)| at),
            false => &now,
        };
        let all = threads.iter().map(|t| self::news(t, New::From(from)).len());
        // It tells of the unreadable ones again.
        let first_there = threads.iter().flat_map(cards).count() + usize::from(!bad.is_empty());
        let all = all.sum::<usize>() + first_there;
        let cards = match first.saturating_sub(most) {
            0 => String::new(),
            n => format!(", {n} of them open cards on a rule"),
        };
        format!("{more} more{cards}: hgl-ai thread since {from} --limit {all}")
    });
    lines.extend(news.into_iter().map(|(_, line)| line));
    lines.truncate(most);
    // Others' words.
    let lines: Vec<String> = lines.iter().map(|l| text::plain(l, false)).collect();
    let said: String = lines
        .iter()
        .chain(&rest)
        .map(|l| format!("{l}\n"))
        .collect();

    // A thread that cannot be read now keeps its mark: what is new in it comes later.
    let mut marks = given.threads.clone();
    marks.extend(threads.iter().map(|t| (t.id.clone(), Mark::of(t))));
    let next = Given {
        at: now.clone(),
        threads: marks,
        unreadable: bad.clone(),
    };
    let value = json!({ "from": from, "at": now, "lines": lines, "more": more, "rest": rest,
        "unreadable": bad, "next": next.encoded(MAX_NEXT_BYTES) });
    Ok(Done::new(value, said))
}

/// The proposals of `t` for a key of the rules that have no end yet.
fn cards(t: &Thread) -> impl Iterator<Item = String> {
    let open = |p: &&Proposal| matches!(p.act, Act::Rule | Act::Way) && !p.state.ended();
    t.proposals.iter().filter(open).map(move |p| {
        let body = p.request.as_ref().map_or(&Value::Null, |r| &r["body"]);
        let key = match (body["key"].as_str(), body["revert"].as_u64()) {
            (Some(key), _) => format!(", {key}"),
            (None, Some(n)) => format!(", back to revision {n}"),
            (None, None) => String::new(),
        };
        format!(
            "open card on a rule {}/{}{key}: {}",
            t.id,
            signed(&p.id, &p.at),
            decision_line(&p.sentence)
        )
    })
}

/// What is new in `t`, each line with its time: its decisions, its changes, and the thread.
fn news(t: &Thread, new: New) -> Vec<(String, String)> {
    let said = (t.older..).zip(&t.messages);
    let said: Vec<&Message> = said
        .filter(|(n, m)| new.message(*n, m))
        .map(|(_, m)| m)
        .collect();
    let mut news = Vec::new();
    for d in &t.decisions {
        // A message says that it was corrected or struck, and when.
        let again = ["corrected", "struck"].map(|what| format!("Decision {} {what}: ", d.id));
        let mut last = said.iter().rev();
        let again = last.find(|m| again.iter().any(|a| m.body.starts_with(a.as_str())));
        let made = new.decision(d).then_some(&d.at);
        if let Some(at) = again.map(|m| &m.at).or(made) {
            news.push((at.clone(), format!("decision {}/{}", t.id, d.shown())));
        }
    }
    for c in t.changes.iter().filter(|c| new.change(c)) {
        let short = Change {
            what: decision_line(&c.what),
            ..c.clone()
        };
        let line = format!("change {}/{}, {}", t.id, c.id, short.shown());
        news.push((c.at.clone(), line));
    }
    // The words of a day's terminal are not the chat's.
    if t.day.is_some() || said.is_empty() && !new.updated(t) {
        return news;
    }
    let begun = if new.begun(t) { "new, " } else { "" };
    let (at, what) = match said.last() {
        Some(last) => {
            let (n, by) = (said.len(), last.signature());
            (&last.at, format!("messages: {n}, the last from {by}"))
        }
        None => (&t.updated_at, signed("changed", &t.updated_at)),
    };
    let title = decision_line(&t.title);
    let line = format!("thread {}, {begun}{}, {what}: {title}", t.id, t.state);
    news.push((at.clone(), line));
    news
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_next_that_is_too_large_is_not_given() {
        let given = Given::default();
        let size = json!(given).to_string().len();
        assert_eq!(given.encoded(size), json!(given));
        assert_eq!(given.encoded(size - 1), Value::Null);
    }
}
