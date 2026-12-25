//! `req.owner.find`: a search of the threads and the lines of the day, and the messages
//! around a place in one thread, both from the texts in memory ([`crate::index`]).
//!
//! **A row's time.** A thread stands at the newest time at which something was said,
//! decided or changed in it, inside `from` and `to`; for `around`, at the nearest one. A
//! decision and a line of the day have their own.
//!
//! **`next`** names the last row given and the version of the index that the first page
//! saw. A thread that changes after that keeps its place in the pages that follow, so none
//! is given twice or passed over. It holds for one start of the unit.

use std::{cmp::Reverse, collections::BTreeSet};

use hgl_ai_kit::clock::parse_stamp;
use serde::Deserialize;
use serde_json::{Value, json, to_value};

use crate::{
    event::{Refused, refuse},
    index::{Entry, Held, Line},
    links::Links,
    model::{self, ChangeKind, Decision, Via, derived, parse_issue},
    text::{self, Found, places, terms},
};

/// The bounds of an answer ([`crate::settings::Tuning`]).
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// The rows of one answer, where the request names no number, and at most.
    pub rows: usize,
    /// The hits of one thread.
    pub hits: usize,
    /// Characters of a hit's sentence on each side of it.
    pub side: usize,
    /// The messages on each side of a place, where the request names no number, and at
    /// most.
    pub around: usize,
    /// Bytes of the answer, encoded.
    pub size: usize,
}

/// `req.owner.find`, whose body its contract accepts.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Query {
    words: Option<String>,
    from: Option<String>,
    to: Option<String>,
    around: Option<String>,
    projects: Vec<String>,
    changes: Vec<ChangeKind>,
    decided: bool,
    via: Option<Via>,
    limit: Option<u64>,
}

impl Query {
    fn within(&self, at: &str) -> bool {
        self.from.as_deref().is_none_or(|from| at >= from)
            && self.to.as_deref().is_none_or(|to| at < to)
    }

    /// Of one of the projects, where any is named.
    fn about<'a>(&self, repos: impl IntoIterator<Item = &'a str>) -> bool {
        self.projects.is_empty()
            || repos
                .into_iter()
                .any(|r| self.projects.iter().any(|p| p.eq_ignore_ascii_case(r)))
    }

    /// Seconds from the time that the list is around, or none.
    fn distance(&self, at: &str) -> i64 {
        let around = self.around.as_deref().and_then(parse_stamp);
        around.map_or(0, |around| {
            parse_stamp(at).map_or(i64::MAX, |at| (at - around).num_seconds().abs())
        })
    }

    /// The order of the rows, the first one least.
    fn rank(&self, at: &str, id: &str) -> Rank {
        (self.distance(at), Reverse((at.to_owned(), id.to_owned())))
    }
}

type Rank = (i64, Reverse<(String, String)>);

enum What<'a> {
    Thread(&'a Entry),
    Decision(&'a Entry, &'a Decision),
    Line(&'a Line),
}

struct Row<'a> {
    rank: Rank,
    what: What<'a>,
}

/// Where a search goes on: `<start>-<version>-<fields>-<time>-<row>`.
struct Next<'a> {
    start: &'a str,
    version: u64,
    fields: &'a str,
    at: &'a str,
    id: &'a str,
}

impl<'a> Next<'a> {
    fn read(s: &'a str) -> Option<Self> {
        let mut parts = s.splitn(5, '-');
        let mut part = || parts.next();
        Some(Self {
            start: part()?,
            version: part()?.parse().ok()?,
            fields: part()?,
            at: part()?,
            id: part()?,
        })
    }

    fn written(&self) -> String {
        let Self {
            start,
            version,
            fields,
            at,
            id,
        } = self;
        format!("{start}-{version}-{fields}-{at}-{id}")
    }
}

/// What the search is for, whichever page of it is asked.
fn fields(body: &Value) -> String {
    let mut body = body.clone();
    if let Some(fields) = body.as_object_mut() {
        fields.remove("after");
        fields.remove("limit");
    }
    derived("find", &body.to_string())[..8].to_owned()
}

/// Answer the request `body`, whose contract accepts it, from the index of the start `boot`.
pub fn find(held: &Held, boot: &str, body: &Value, bounds: &Bounds) -> Result<Value, Refused> {
    match body["thread"].as_str() {
        Some(thread) => place(held, thread, body, bounds),
        None => search(held, boot, body, bounds),
    }
}

fn search(held: &Held, boot: &str, body: &Value, bounds: &Bounds) -> Result<Value, Refused> {
    let q: Query = serde_json::from_value(body.clone()).map_err(|e| refuse(e.to_string()))?;
    let words = q.words.as_deref().map(terms).unwrap_or_default();
    if q.words.is_some() && words.is_empty() {
        return Err(refuse("there is no word to look for"));
    }
    let fields = fields(body);
    let next = match body["after"].as_str() {
        None => None,
        Some(after) => {
            let next = Next::read(after).filter(|n| n.start == boot);
            let next = next.ok_or_else(|| {
                refuse("this search cannot go on, since the unit has started again: search anew")
            })?;
            if next.fields != fields {
                return Err(refuse("`after` is of a search with other fields"));
            }
            Some(next)
        }
    };
    let version = next.as_ref().map_or(held.version, |n| n.version);
    let mut rows = rows(held, &q, &words, version);
    if let Some(next) = &next {
        let last = q.rank(next.at, next.id);
        rows.retain(|row| row.rank > last);
    }
    rows.sort_by(|a, b| a.rank.cmp(&b.rank));
    let limit = q.limit.map_or(bounds.rows, |n| {
        usize::try_from(n).map_or(bounds.rows, |n| n.min(bounds.rows))
    });
    let found = rows.len();
    let (mut size, mut page) = (0, Vec::new());
    for row in rows.into_iter().take(limit) {
        let value = match row.what {
            What::Thread(e) => {
                // What stands around the hits leaves them half of an answer.
                let around = len(&shown(e, bounds.size / 2)) + HITS;
                let room = bounds.size.saturating_sub(around);
                with_hits(e, hits(e, &q, &words, bounds, room), bounds.size)
            }
            What::Decision(e, d) => {
                // Whole, where it fits with the least that a row has.
                let around = len(&shown(e, 0)) + HITS + 1;
                let hit = decision(d, &words, bounds).1;
                let hit = fitted(hit, bounds.size.saturating_sub(around));
                with_hits(e, vec![hit], bounds.size)
            }
            What::Line(line) => fitted(line.value.clone(), bounds.size.saturating_sub(1)),
        };
        size += len(&value) + 1;
        // One row is always given, so that a search goes on.
        if size > bounds.size && !page.is_empty() {
            break;
        }
        page.push((row, value));
    }
    let last = page.last().filter(|_| page.len() < found);
    let next = last.map(|(Row { rank, .. }, _)| {
        let (_, Reverse((at, id))) = rank;
        let next = Next {
            start: boot,
            version,
            fields: &fields,
            at,
            id,
        };
        next.written()
    });
    // The nearest rows were chosen; they too go by time.
    page.sort_by(|(a, _), (b, _)| a.rank.1.cmp(&b.rank.1));
    let (days, threads): (Vec<_>, Vec<_>) = page
        .into_iter()
        .partition(|(row, _)| matches!(row.what, What::Line(_)));
    let values = |rows: Vec<(Row, Value)>| rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>();
    let mut out = json!({ "threads": values(threads), "days": values(days) });
    if let Some(next) = next {
        out["next"] = json!(next);
    }
    Ok(out)
}

/// Every row of the search, as they stood at `version`.
fn rows<'a>(held: &'a Held, q: &Query, words: &[String], version: u64) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    let has = |texts: &[&String]| {
        words
            .iter()
            .all(|w| texts.iter().any(|text| text.contains(w.as_str())))
    };
    for e in held.threads.values() {
        let t = &e.thread;
        let changed = q.changes.is_empty() || t.changes.iter().any(|c| q.changes.contains(&c.kind));
        let said_there = q.via.is_none() || t.messages.iter().any(|m| m.via == q.via);
        if !changed || !said_there {
            continue;
        }
        let projects = || t.projects.iter().map(String::as_str);
        if q.decided {
            let title = &e.head;
            for (d, line) in t.decisions.iter().zip(&e.decided) {
                let own = d
                    .issue
                    .as_deref()
                    .and_then(parse_issue)
                    .map(|(repo, _)| repo);
                if d.struck_at.is_none()
                    && q.within(&d.at)
                    && q.about(projects().chain(own.as_deref()))
                    && has(&[line, title])
                {
                    rows.push(Row {
                        rank: q.rank(&d.at, &format!("{}/{}", t.id, d.id)),
                        what: What::Decision(e, d),
                    });
                }
            }
            continue;
        }
        let there = e.moments.iter().filter(|(_, since)| **since <= version);
        let there = there.map(|(at, _)| at).filter(|at| q.within(at));
        let rank = there.map(|at| q.rank(at, &t.id)).min();
        let Some(rank) = rank.filter(|_| q.about(projects())) else {
            continue;
        };
        let texts: Vec<&String> = [&e.head]
            .into_iter()
            .chain(&e.said)
            .chain(&e.decided)
            .collect();
        if has(&texts) {
            rows.push(Row {
                rank,
                what: What::Thread(e),
            });
        }
    }
    // A line of a day is no thread, so it has no decision, no change of one and no channel.
    if q.decided || !q.changes.is_empty() || q.via.is_some() {
        return rows;
    }
    for line in held.days.values().flatten() {
        if q.within(&line.at) && q.about(line.repo.as_deref()) && has(&[&line.text]) {
            rows.push(Row {
                rank: q.rank(&line.at, &line.id),
                what: What::Line(line),
            });
        }
    }
    rows
}

/// The bytes of `,"hits":[]` and of the comma after a row.
const HITS: usize = 11;
/// Bytes of one text of a row that is too large.
const CLIP: usize = 1024;

/// `row` in `max` bytes, encoded: where it is larger its texts are shortened, and then its
/// lists.
fn fitted(mut row: Value, max: usize) -> Value {
    if len(&row) <= max {
        return row;
    }
    clip(&mut row);
    for field in ["projects", "hosts"] {
        let mut over = len(&row).saturating_sub(max);
        if let Some(all) = row.get_mut(field).and_then(Value::as_array_mut) {
            while over > 0
                && let Some(last) = all.pop()
            {
                over = over.saturating_sub(len(&last) + 1);
            }
        }
    }
    row
}

fn len(v: &Value) -> usize {
    v.to_string().len()
}

fn clip(v: &mut Value) {
    match v {
        Value::String(text) => {
            model::shorten_with(text, CLIP, model::CLIPPED);
        }
        Value::Array(all) => all.iter_mut().for_each(clip),
        Value::Object(fields) => fields.values_mut().for_each(clip),
        _ => {}
    }
}

/// A thread's row without its hits, in `max` bytes.
fn shown(e: &Entry, max: usize) -> Value {
    let t = &e.thread;
    let mut v = json!({ "id": t.id, "title": t.title, "kind": t.kind, "state": t.state,
        "updated_at": t.updated_at });
    if !t.projects.is_empty() {
        v["projects"] = json!(t.projects);
    }
    fitted(v, max)
}

/// A thread's row with `hits`, in `max` bytes with the comma after it.
fn with_hits(e: &Entry, hits: Vec<Value>, max: usize) -> Value {
    let size: usize = hits.iter().map(|hit| len(hit) + 1).sum();
    let mut row = shown(e, max.saturating_sub(size + HITS));
    if !hits.is_empty() {
        row["hits"] = json!(hits);
    }
    row
}

fn with_text(mut v: Value, found: Found) -> Value {
    v["hit"] = json!(found.hit);
    for (field, text) in [("before", found.before), ("after", found.after)] {
        if !text.is_empty() {
            v[field] = json!(text);
        }
    }
    v
}

/// A decision's hit, with the words in its line where they are there, and how many are.
fn decision(d: &Decision, words: &[String], bounds: &Bounds) -> (usize, Value) {
    let v = json!({ "decision": d });
    let found = places(&d.line, words, bounds.side).into_iter();
    match found.max_by_key(|f| f.terms) {
        Some(found) => (found.terms, with_text(v, found)),
        None => (0, v),
    }
}

/// The places of the words in a thread, in its order. Where there are too many, those in
/// the time that is asked for come first, then those with the most words, then the newest.
/// Encoded they take at most `room` bytes, so that the row fits in one answer.
fn hits(e: &Entry, q: &Query, words: &[String], bounds: &Bounds, mut room: usize) -> Vec<Value> {
    let any = |text: &String| words.iter().any(|w| text.contains(w.as_str()));
    let t = &e.thread;
    let mut all: Vec<(&str, usize, Value)> = Vec::new();
    let mut told = BTreeSet::new();
    for (d, _) in t.decisions.iter().zip(&e.decided).filter(|(_, l)| any(l)) {
        // The message that only records it.
        told.insert(format!("Decision {}: {}", d.id, d.line));
        let (terms, v) = decision(d, words, bounds);
        all.push((&d.at, terms, v));
    }
    let decisions = all.len();
    let said = t.messages.iter().zip(&e.said).filter(|(_, s)| any(s));
    for (m, _) in said.filter(|(m, _)| !told.contains(&m.body)) {
        for found in places(&m.body, words, bounds.side) {
            let v = json!({ "message": m.id, "at": m.at });
            all.push((&m.at, found.terms, with_text(v, found)));
        }
    }
    // A decision stands after the message of its time that it rests on.
    all.rotate_left(decisions);
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|n| all[*n].0);
    let mut best = order.clone();
    best.sort_by_key(|n| Reverse((q.within(all[*n].0), all[*n].1, all[*n].0, *n)));
    best.truncate(bounds.hits);
    best.retain(|n| {
        let size = len(&all[*n].2) + 1;
        let fits = size <= room;
        if fits {
            room -= size;
        }
        fits
    });
    order.retain(|n| best.contains(n));
    order.into_iter().map(|n| all[n].2.take()).collect()
}

/// What a person reads of an answer to `req.owner.find`. The text is others' words. The messages of
/// a place have a link for each `repo#n` where the forge's address is known.
pub fn printed(v: &Value, forge: Option<&str>) -> String {
    match v["thread"].as_str() {
        Some(thread) => text::plain(&printed_place(thread, v, forge), true),
        None => printed_rows(v),
    }
}

fn printed_place(thread: &str, v: &Value, forge: Option<&str>) -> String {
    let all = v["messages"].as_array().into_iter().flatten();
    let all: Vec<_> = all
        .filter_map(|m| model::Message::deserialize(m).ok())
        .collect();
    let id = |m: Option<&model::Message>| m.and_then(|m| m.id.clone()).unwrap_or_default();
    let more = |n: &Value, which: &str, last: String| match n.as_u64() {
        None | Some(0) => String::new(),
        Some(n) => format!("({n} {which}: hgl-ai thread show {thread} --at {last})\n"),
    };
    let mut s = more(&v["older"], "older", id(all.first()));
    for m in &all {
        let gap = if s.is_empty() { "" } else { "\n" };
        let seats = [Some(&m.sender), m.fate.taken_by.as_ref()];
        let links = Links::new(forge, seats.into_iter().flatten().map(String::as_str));
        let shown = links.text(&m.shown());
        s.push_str(&format!("{gap}[{}] {shown}", id(Some(m))));
    }
    let newer = more(&v["newer"], "newer", id(all.last()));
    if !newer.is_empty() {
        s.push_str(&format!("\n{newer}"));
    }
    s
}

fn printed_rows(v: &Value) -> String {
    let time = |at: &Value| {
        let at = at.as_str().unwrap_or_default();
        parse_stamp(at).map_or_else(
            || at.to_owned(),
            |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
        )
    };
    let rows = |field: &str| v[field].as_array().cloned().unwrap_or_default();
    let threads = rows("threads").into_iter().map(|t| {
        let word = |field: &str| t[field].as_str().unwrap_or_default().to_owned();
        let mut s = format!(
            "{}\t{}\t{}\t{}\t{}\n",
            time(&t["updated_at"]),
            word("id"),
            word("state"),
            word("kind"),
            text::plain(&word("title"), false)
        );
        for hit in t["hits"].as_array().into_iter().flatten() {
            let part = |field: &str| hit[field].as_str().unwrap_or_default();
            let place = match Decision::deserialize(&hit["decision"]) {
                Ok(d) => format!("decision {}", d.shown()),
                Err(_) => format!(
                    "{} {}: {}[{}]{}",
                    time(&hit["at"]),
                    part("message"),
                    part("before"),
                    part("hit"),
                    part("after")
                ),
            };
            s.push_str(&format!("    {}\n", text::plain(&place, false)));
        }
        (word("updated_at"), s)
    });
    let days = rows("days").into_iter().map(|line| {
        let word = |field: &str| line[field].as_str().unwrap_or_default().to_owned();
        let thread = line["thread"].as_str();
        let thread = thread.map(|t| format!(" ({t})")).unwrap_or_default();
        let said = format!("{}: {}{thread}", word("kind"), word("text"));
        let s = format!("{}\t{}\n", time(&line["at"]), text::plain(&said, false));
        (word("at"), s)
    });
    // Each list goes by time already; between them the newer stands first.
    let (mut threads, mut days) = (threads.peekable(), days.peekable());
    let mut s = String::new();
    loop {
        let thread = match (threads.peek(), days.peek()) {
            (Some((t, _)), Some((d, _))) => t >= d,
            (t, _) => t.is_some(),
        };
        let row = if thread { threads.next() } else { days.next() };
        let Some((_, row)) = row else { break };
        s.push_str(&row);
    }
    if s.is_empty() {
        s.push_str("nothing found\n");
    }
    if let Some(next) = v["next"].as_str() {
        s.push_str(&format!("There is more: the same with --after {next}\n"));
    }
    s
}

/// The messages around a place, whole: as many as are asked for and fit in one answer, the
/// nearest first.
fn place(held: &Held, thread: &str, body: &Value, bounds: &Bounds) -> Result<Value, Refused> {
    let entry = held.threads.get(thread);
    let t = &entry
        .ok_or_else(|| refuse(format!("no thread {thread}")))?
        .thread;
    let id = body["message"].as_str().unwrap_or_default();
    let at = t.messages.iter().position(|m| m.id.as_deref() == Some(id));
    let at = at.ok_or_else(|| refuse(format!("no message {id} in {thread}")))?;
    let asked = |field: &str| {
        let n = body[field].as_u64().map(usize::try_from);
        n.map_or(bounds.around, |n| {
            n.map_or(bounds.around, |n| n.min(bounds.around))
        })
    };
    let encoded = |m: &model::Message| to_value(m).expect("a message is JSON");
    let own = encoded(&t.messages[at]);
    let mut size = own.to_string().len() + 1;
    if size > bounds.size {
        return Err(refuse(format!(
            "message {id} does not fit in one answer: `hgl-ai thread show {thread}` reads it"
        )));
    }
    let mut before = t.messages[..at]
        .iter()
        .rev()
        .take(asked("before"))
        .peekable();
    let mut after = t.messages[at + 1..].iter().take(asked("after")).peekable();
    let (mut older, mut newer) = (Vec::new(), Vec::new());
    while before.peek().is_some() || after.peek().is_some() {
        let back = after.peek().is_none() || before.peek().is_some() && older.len() <= newer.len();
        let (side, from) = match back {
            true => (&mut older, before.next()),
            false => (&mut newer, after.next()),
        };
        let Some(v) = from.map(encoded) else { break };
        size += v.to_string().len() + 1;
        if size > bounds.size {
            break;
        }
        side.push(v);
    }
    let left = (at - older.len()) as u64 + t.older;
    let right = t.messages.len() - 1 - at - newer.len();
    older.reverse();
    older.push(own);
    older.extend(newer);
    Ok(json!({ "thread": thread, "messages": older, "older": left, "newer": right }))
}
