//! The deputy's turn for the owner's words in a thread (hgl-ai#3961; design/v3/9-chat.md,
//! "The deputy"). No session is kept: each turn starts from the base layers, the thread's
//! record and what was done since the seat's last turn. It has no tree, no round end and no
//! handoff. It can only answer in that thread, and propose an act there ([`crate::act`]). An
//! event that wakes it has a turn of the same kind (hgl-ai#3986), in which it writes in the
//! thread of the event's subject, and proposes only in the one that the note names.
use crate::{
    Env, act,
    ask::{self, KIND},
    bare::{Bare, stopped},
    base,
    job::{Job, id},
    limits::Limits,
    note_send::Outbox,
    prepared::Bridge,
    prompt,
    relay::{self, THREADS},
    soft_limit::Control,
};
use anyhow::{Result, ensure};
use hgl_ai_kit::clock::parse_stamp;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{cell::RefCell, io::Write};

pub const ROLE: &str = "deputy";

/// The notifier's note that an event wants the deputy (`wakes` in the rules).
pub const WAKE: &str = "note.wake";

/// The thread that the note's words are in, as the bridge read it when the turn started.
#[derive(Deserialize)]
pub struct Thread {
    pub revision: u64,
    pub record: Value,
}

/// The thread that the turn writes in: that of the owner's words, or the one that the event is
/// of. `None`: the event's link is of no thread.
pub fn thread(j: &Job) -> Option<&str> {
    if !j.woken() {
        return crate::said::thread(j);
    }
    // As the notifier links a thread of the console.
    let link = j.items()[0].note["body"]["event"]["link"].as_str()?;
    let (_, id) = link.rsplit_once("/t/")?;
    ask::names_thread(id).then_some(id)
}

/// The thread of the turn's note, the only one in which it proposes an act. The bridge refuses
/// a proposal in any other. `None`: a wake that names none.
pub fn noted(j: &Job) -> Option<&str> {
    if !j.woken() {
        return crate::said::thread(j);
    }
    let id = j.items()[0].note["env"]["about"]["ask"].as_str()?;
    ask::names_thread(id).then_some(id)
}

/// The thread that the wake names (`env.about.ask`), for an event whose link names none. The
/// deputy writes there where it found no other thread of the subject, and its message opens
/// the thread where it is not there yet (hgl-ai#5249).
pub fn fallback(j: &Job) -> Option<&str> {
    if !j.woken() || thread(j).is_some() {
        return None;
    }
    noted(j)
}

/// Whether `body` is a wake's: an event with its link, at a stage that sends a note.
fn wakes(body: &Value) -> bool {
    let text = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let event = &body["event"];
    let until = body.get("until");
    ["kind", "title", "link"]
        .iter()
        .all(|key| text(&event[*key]))
        && event["id"].as_str().is_some_and(id)
        && body.get("more").is_none_or(Value::is_u64)
        && match body["stage"].as_str() {
            Some("beside") => until.is_none(),
            Some("instead") => {
                until.is_some_and(|t| t.as_str().is_some_and(|t| parse_stamp(t).is_some()))
            }
            _ => false,
        }
}

/// The one note of the turn. [`Job::parse`] has checked the seat and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("expected one note")
    };
    let (env, body) = (&item.note["env"], &item.note["body"]);
    let addressed = match (env.get("to"), env.get("to_parts")) {
        (Some(to), None) => *to == j.seat["name"],
        (None, Some(parts)) => *parts == j.seat,
        _ => false,
    };
    let words = || {
        env["kind"] == "note.said"
            && env["sender"] == "owner"
            && body["text"].as_str().is_some_and(|s| !s.trim().is_empty())
            && body
                .get("message")
                .is_none_or(|m| m.as_str().is_some_and(id))
    };
    let wake = || env["kind"] == WAKE && env["sender"] == "notifier" && wakes(body);
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && j.life.is_none()
            && j.resume().is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["v"] == 1
            && addressed
            && (words() || wake()),
        "the deputy's turn takes one note.said of the owner or one note.wake of the notifier, \
         in a new session"
    );
    let thread = thread(j).filter(|id| ask::names_thread(id));
    ensure!(
        thread.is_some() || j.woken(),
        "the owner's words name no thread to answer in"
    );
    ensure!(
        j.owner_thread
            .as_ref()
            .is_none_or(|t| t.record["id"].as_str() == thread.or(fallback(j))),
        "the record is not of the thread that the note names"
    );
    ensure!(
        j.since.as_deref().is_none_or(|s| parse_stamp(s).is_some()),
        "`since` is no time"
    );
    Ok(())
}

/// What the event that woke the turn is of, where its title names that: the unit of a
/// roll-back, else a task or a repository. The note has no field for it (hgl-ai#5138), so
/// this reads the beginning that the notifier gives a title (`units/notifier/src/item.rs`),
/// which stands before every word of a reason. Any other title has no subject.
pub fn subject(j: &Job) -> Option<String> {
    let event = &j.items()[0].note["body"]["event"];
    let title = event["title"].as_str()?;
    const REPO: &str = "[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}";
    let form = match event["kind"].as_str()? {
        "evt.deploy.rolled_back" => {
            "^([a-z][a-z0-9-]{0,31}) [0-9a-f]{12} rolled back on ".to_owned()
        }
        "evt.coordinator.decision" | "evt.builder.fault" | "evt.release.stopped" => {
            format!("^({REPO}(?:#[0-9]+)?)[ :]")
        }
        "evt.receiver.report" => format!("^landing on ({REPO}(?:#[0-9]+)?)[ :]"),
        kind if kind.ends_with(".override") => {
            format!("^override [a-z0-9-]+ [a-z0-9-]+ ({REPO}#[0-9]+) ")
        }
        _ => return None,
    };
    // This stands where the event names no repository. A unit can be called `the`.
    let on = title.strip_prefix("landing on ").unwrap_or(title);
    if on.starts_with("the fleet ") || on.starts_with("the fleet:") {
        return None;
    }
    let form = regex::Regex::new(&form).expect("static pattern");
    Some(form.captures(title)?.get(1)?.as_str().to_owned())
}

/// Whether `text` has `subject` as a word of its own. Unit owner finds a word inside a longer
/// one too.
fn has(text: &str, subject: &str) -> bool {
    // The mark of a cut is part of its word, which is not whole then.
    let part = |c: char| c.is_alphanumeric() || "_-.#\u{2026}".contains(c);
    let mut words = text.split(|c: char| !part(c));
    words.any(|word| word.trim_matches('.').eq_ignore_ascii_case(subject))
}

fn text<'a>(of: &'a Value, key: &str) -> &'a str {
    of[key].as_str().unwrap_or_default()
}

/// Whether `row`, a thread of a search's answer, names `subject` in its title or in a
/// sentence that was found.
fn names(row: &Value, subject: &str) -> bool {
    let mut hits = row["hits"].as_array().into_iter().flatten();
    has(text(row, "title"), subject)
        || hits.any(|hit| {
            let sentence = ["before", "hit", "after"].map(|key| text(hit, key));
            has(&sentence.concat(), subject)
        })
}

/// Whether a thread's `record` names `subject`: by its issue, or in any text that unit owner
/// searches. A search's answer has neither the issue nor what was asked.
fn about(record: &Value, subject: &str) -> bool {
    let own = ["title", "issue", "context", "question", "reason", "example"];
    if own.iter().any(|key| has(text(record, key), subject)) {
        return true;
    }
    let lists: [(&str, &[&str]); 3] = [
        ("options", &["line", "consequence"]),
        ("messages", &["body"]),
        ("decisions", &["line"]),
    ];
    let listed = lists.iter().any(|(list, keys)| {
        let mut all = record[*list].as_array().into_iter().flatten();
        all.any(|one| keys.iter().any(|key| has(text(one, key), subject)))
    });
    let answer = &record["answer"];
    listed
        || ["text", "note"]
            .iter()
            .any(|key| has(text(answer, key), subject))
}

/// The threads in the bridge's answer `line` to a woken run's request `send`, whatever words
/// it searched for: those that name the event's subject there, and all of them. The run may
/// write in one of the first, and in another once [`look`] has read its record.
pub fn found(j: &Job, send: &Value, line: &[u8]) -> (Vec<String>, Vec<String>) {
    let (mut named, mut all) = (Vec::new(), Vec::new());
    if !j.woken() || send["kind"] != THREADS {
        return (named, all);
    }
    let Some(subject) = subject(j) else {
        return (named, all);
    };
    let answer = value(line).unwrap_or_default();
    for row in answer["threads"].as_array().into_iter().flatten() {
        let Some(id) = row["id"].as_str().filter(|id| ask::names_thread(id)) else {
            continue;
        };
        if names(row, &subject) {
            named.push(id.into());
        }
        all.push(id.into());
    }
    (named, all)
}

/// Before a woken run writes in `to`: where a search returned that thread and its answer does
/// not show the event's subject, read the thread's record for it.
pub async fn look(
    bridge: Option<&Bridge>,
    j: &Job,
    out: &RefCell<Outbox>,
    to: Option<&str>,
) -> Result<(), String> {
    let waits = |id: &&str| {
        let out = out.borrow();
        out.searched.contains(*id) && !out.found.contains(*id)
    };
    if !j.woken() || thread(j).is_some() || (to.is_some() && to == fallback(j)) {
        return Ok(());
    }
    let (Some(id), Some(subject)) = (to.filter(waits), subject(j)) else {
        return Ok(());
    };
    let bridge = bridge.ok_or("this turn has no bridge")?;
    let asked = json!({"doc":format!("doc.owner.thread.{id}")});
    let read = match relay::own(bridge, "read", &asked).await {
        Ok(Some(line)) => value(&line),
        Ok(None) => Err("no answer came".into()),
        Err(why) => Err(why),
    };
    // The bridge's answer for a document that is not there is no error.
    let read = read.and_then(|record| match record.is_object() {
        true => Ok(record),
        false => Err("it is not there".into()),
    });
    let record = read.map_err(|why| {
        format!("nothing is written in {id}, since its record was not read: {why}. Try again")
    })?;
    if about(&record, &subject) {
        out.borrow_mut().found.insert(id.into());
    }
    Ok(())
}

/// Why a woken run may not propose an act now, if it may not (hgl-ai#5249). The owner did not
/// ask for it, so the message that says why comes first, in the same thread. That message also
/// opens the thread where it is not there yet.
pub fn unproposed(j: &Job, out: &Outbox) -> Option<String> {
    if !j.woken() {
        return None;
    }
    let Some(own) = noted(j) else {
        return Some(
            "the note of this event names no thread to propose in. Say in words what you propose"
                .into(),
        );
    };
    if ask::replied(&out.messages, own, false) {
        return None;
    }
    let other = thread(j).is_some_and(|id| id != own);
    Some(if other || out.messages.iter().any(ask::is_words) {
        format!(
            "this turn proposes in {own} alone, after a message there, and its one message is \
             for another thread. What it proposes is said in that message, in words"
        )
    } else {
        format!(
            "this turn proposes in {own} alone, and only after its message there. If that is the \
             thread to write in, send the message first and then propose again"
        )
    })
}

/// Why the deputy may not say `body` in `thread`, if it may not. `out`: what the run gave to
/// send before, and what it found.
pub fn refusal(j: &Job, out: &Outbox, thread: Option<&str>, body: &Value) -> Option<String> {
    let given = self::thread(j);
    if body["type"] != "message" {
        let own = given.or(fallback(j)).unwrap_or("ID");
        return Some(format!(
            "the deputy opens and withdraws no question. Ask back in the thread: `hgl-ai ask \
             reply {own} --asks-back --body-file -`"
        ));
    }
    if j.woken() && out.messages.iter().any(ask::is_words) {
        return Some("an event gets one message, and this turn has sent it".into());
    }
    match given {
        Some(own) if thread != Some(own) => {
            return Some(format!("this turn writes in {own} alone"));
        }
        None if !thread.is_some_and(|id| out.found.contains(id) || Some(id) == fallback(j)) => {
            return Some(match (subject(j), fallback(j)) {
                (Some(subject), Some(own)) => format!(
                    "this turn writes in a thread that it found for the subject of the event, \
                     and that names {subject} as a word of its own, or else in {own}. Search \
                     with `hgl-ai thread find {subject}`. If none is found, write in {own}"
                ),
                (None, Some(own)) => format!("this turn writes in {own} alone"),
                (Some(subject), None) => format!(
                    "this turn writes only in a thread that it found for the subject of the \
                     event, and that names {subject} as a word of its own. Search with `hgl-ai \
                     thread find {subject}`. If none is found, write nothing"
                ),
                (None, None) => {
                    "this turn has no thread to write in: the title of the event names no \
                         subject. Write nothing"
                        .into()
                }
            });
        }
        _ => {}
    }
    let own = thread.unwrap_or_default();
    if body.get("outcome").is_some() {
        let why = if j.woken() {
            "the deputy changes nothing, so it has no outcome to state. Say it without --outcome"
        } else {
            "the deputy changes nothing, so it has no outcome to state. Propose the \
             act with `hgl-ai act`, and say so without --outcome"
        };
        return Some(why.into());
    }
    let mark = mark(own, "");
    let mut links = body["links"].as_array().into_iter().flatten();
    let marks = links.any(|l| l["to"].as_str().is_some_and(|to| to.starts_with(&mark)));
    if marks {
        return Some(format!(
            "a link to {mark}MESSAGE says which message is answered, and the turn adds it. Link \
             the thread as doc.owner.thread.{own}"
        ));
    }
    let linked = body["links"].as_array().is_some_and(|l| !l.is_empty());
    (!linked && body["unknown"] != true && body["asks_back"] != true).then(|| {
        "nothing was sent: a message says what it rests on. Send it again with `--link TO=TEXT` \
         for each record, with `--unknown` where you do not know, or with `--asks-back` where \
         you ask the owner back"
            .into()
    })
}

fn messages(j: &Job) -> &[Value] {
    let record = j.owner_thread.as_ref().map(|t| &t.record["messages"]);
    record
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// What a message of the deputy links for the owner's `message` that it answers. The
/// thread's record keeps it, so any host knows by it what is answered.
fn mark(thread: &str, message: &str) -> String {
    format!("doc.owner.thread.{thread}/{message}")
}

/// Put before the links of `body` one for each of `answered`. A record at its bound keeps
/// the first links.
fn link(j: &Job, answered: &[&str], body: &mut Value) {
    let thread = thread(j).unwrap_or_default();
    let mut links: Vec<_> = answered
        .iter()
        .map(|m| json!({"to":mark(thread, m),"text":"the message answered"}))
        .collect();
    if let Some(given) = body.get_mut("links").and_then(Value::as_array_mut) {
        links.append(given);
    }
    if !links.is_empty() {
        body["links"] = json!(links);
    }
}

/// Mark an answer of the run with every message that the run was given to answer.
pub fn stamp(j: &Job, body: &mut Value) {
    link(j, &waiting(j).0, body);
}

/// Whether one of `messages` is the deputy's answer to the owner's `message`. Its link says
/// so, not its time: a run can be over in the second in which it began.
fn answers<'a>(j: &Job, messages: impl IntoIterator<Item = &'a Value>, message: &str) -> bool {
    let mark = mark(crate::said::thread(j).unwrap_or_default(), message);
    messages
        .into_iter()
        .filter(|m| m["sender"] == j.seat["name"])
        .filter_map(|m| m["links"].as_array())
        .flatten()
        .any(|l| l["to"] == *mark)
}

/// Whether the owner's `message` is answered, by the record and by what [`lookup`] read.
fn covered(j: &Job, message: &str) -> bool {
    let whole = j.whole.get().into_iter().flatten();
    answers(j, messages(j).iter().chain(whole), message)
}

/// The owner's message that the note is of. A wake is of none.
fn own(j: &Job) -> Option<&str> {
    if j.woken() {
        return None;
    }
    j.items()[0].note["body"]["message"].as_str()
}

/// Whether the record has only a part of this text. Unit owner then ends it with a line that
/// says so.
fn shortened(message: &Value) -> bool {
    let last = message["body"].as_str().and_then(|s| s.lines().last());
    last.is_some_and(|line| line.starts_with("[... shortened"))
}

/// The owner's messages that this turn answers: the note's own, and each later one that has
/// no answer. The notes run in order, so an earlier one had its turn. Beside them, the later
/// ones that the record shortens: the run does not see their end, so each is left to its
/// own note.
pub fn waiting(j: &Job) -> (Vec<&str>, Vec<&str>) {
    let Some(own) = own(j) else {
        return Default::default();
    };
    let all = messages(j);
    // A record that no longer has it holds only later ones.
    let from = all.iter().position(|m| m["id"] == own).map_or(0, |i| i + 1);
    let (mut answers, mut cut) = (vec![own], Vec::new());
    for m in &all[from..] {
        let Some(name) = m["id"].as_str().filter(|m| id(m)) else {
            continue;
        };
        if m["sender"] == "owner" && m.get("dropped").is_none() && !covered(j, name) {
            let to = if shortened(m) { &mut cut } else { &mut answers };
            to.push(name);
        }
    }
    (answers, cut)
}

/// Whether the record can have lost the answer to the message `own`: with the message, or
/// from the links of a later one. An answer to a message after it is lost no other way.
fn lossy(j: &Job, own: &str) -> bool {
    let Some(record) = j.owner_thread.as_ref().map(|t| &t.record) else {
        return true;
    };
    let all = messages(j);
    match all.iter().position(|m| m["id"] == own) {
        Some(i) => record["cut"] == true && all[i..].iter().any(|m| m["sender"] == j.seat["name"]),
        None => record["older"].as_u64().is_some_and(|n| n > 0),
    }
}

/// Read the thread's whole messages from `own` on, and put the deputy's in `found`. It ends
/// early where one of them answers `own`, so that no model runs, and where the turn is ended.
async fn lookup(
    j: &Job,
    own: &str,
    control: &mut Control<'_>,
    found: &mut Vec<Value>,
) -> Result<(), String> {
    let thread = crate::said::thread(j).unwrap_or_default();
    let mut from = own.to_owned();
    loop {
        // Unit owner bounds how many messages come after it.
        let place = json!({"thread":thread,"message":from,"before":0});
        let page = search(&place, control).await?;
        let all = page["messages"].as_array();
        let all = all.ok_or("the answer has no messages")?;
        let said = all.iter().filter(|m| m["sender"] == j.seat["name"]);
        found.extend(said.cloned());
        let more = page["newer"].as_u64().is_some_and(|n| n > 0);
        if !more || control.ended().is_some() || answers(j, &*found, own) {
            return Ok(());
        }
        let last = all.last().and_then(|m| m["id"].as_str());
        let last = last.filter(|last| *last != from);
        from = last.ok_or("the answer goes no further")?.to_owned();
    }
}

/// What was done since the seat's last turn: the rows, the newest first, and whether the
/// unit has more of them.
pub type News = Result<(Vec<Value>, bool), String>;

/// The value of unit owner's reply, or why there is none.
fn value(line: &[u8]) -> Result<Value, String> {
    let mut reply: Value = serde_json::from_slice(line).map_err(|_| "the answer is no JSON")?;
    let why = reply["error"].as_str().or(reply["ok"]["reason"].as_str());
    if let Some(why) = why {
        return Err(why.into());
    }
    let value = reply.pointer_mut("/ok/value").map(Value::take);
    Ok(value.unwrap_or_default())
}

/// Ask `req.owner.find` through the turn's bridge.
async fn search(body: &Value, control: &mut Control<'_>) -> Result<Value, String> {
    let bridge = control.bridge.clone().ok_or("this turn has no bridge")?;
    let asked = json!({"kind":THREADS,"body":body});
    reply(relay::own(&bridge, "send", &asked), control).await
}

/// The value that `exchange` brings. An end that is here by then applies, whatever it
/// brings: a step that is over at once leaves the end in the queue.
async fn reply(
    exchange: impl Future<Output = Result<Option<Vec<u8>>, String>>,
    control: &mut Control<'_>,
) -> Result<Value, String> {
    let line = control.step(exchange).await;
    control.heard().await;
    value(&line?.ok_or("no answer came")?)
}

fn rows(value: &Value) -> News {
    let (Some(threads), Some(days)) = (value["threads"].as_array(), value["days"].as_array())
    else {
        return Err("the answer has no list".into());
    };
    let mut rows: Vec<Value> = threads.iter().chain(days).cloned().collect();
    let at = |row: &Value| {
        let at = row["updated_at"].as_str().or(row["at"].as_str());
        at.unwrap_or_default().to_owned()
    };
    rows.sort_by_key(|row| std::cmp::Reverse(at(row)));
    Ok((rows, value.get("next").is_some()))
}

/// As `hgl-ai thread find --from` asks. None: the seat had no turn before.
async fn news(j: &Job, control: &mut Control<'_>) -> Option<News> {
    let since = j.since.as_deref().filter(|_| control.ended().is_none())?;
    let found = search(&json!({"from":since}), control).await;
    Some(found.and_then(|value| rows(&value)))
}

/// What the role read for the run, for its prompt.
pub struct Read {
    pub base: base::Base,
    pub news: Option<News>,
    /// Why it is not known whether what waits has an answer already.
    pub unsure: Option<String>,
}

const NO_ANSWER: &str = "I have no answer: my run ended without one. Please ask again.";
const ENDED: &str = "I have no answer: my run was ended before I gave one. Please ask again if \
     you still want it.";
/// In place of both where the run proposed something: who asks again gets it twice.
const PROPOSED: &str = "My run ended without an answer in words, but it proposed something \
     in this thread. Please look at that before you ask again.";

/// Say in the thread that no answer comes, where nothing else does. A run that died is not
/// this turn's to state: its note runs once more, and then the bridge says that it is over.
/// Nobody waits for a word on an event, which goes to the owner by itself.
fn tell(j: &Job, result: &mut Value) {
    if j.woken() {
        return;
    }
    let thread = crate::said::thread(j).unwrap_or_default();
    let sent = result["messages"].as_array().map_or(&[][..], Vec::as_slice);
    if ask::replied(sent, thread, false) {
        return;
    }
    let proposed = sent.iter().any(act::is_proposal);
    let text = if result["outcome"] == "clean" {
        result["why"] = json!("the run ended without an answer in the thread");
        NO_ANSWER
    } else if result["failure"]["ending"]["kind"] == "controller-ended" {
        ENDED
    } else {
        return;
    };
    let text = if proposed { PROPOSED } else { text };
    let mut body = json!({"type":"message","text":text,"unknown":true});
    // Each later message still has a run of its own.
    link(j, own(j).as_slice(), &mut body);
    let message = json!({"kind":KIND,"about":{"ask":thread},"body":body});
    if let Some(messages) = result["messages"].as_array_mut() {
        messages.insert(0, message);
    }
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    j.reads.begin(j);
    let mut unsure = None;
    if let Some(own) = own(j).filter(|own| !covered(j, own) && lossy(j, own)) {
        let mut found = Vec::new();
        unsure = lookup(j, own, control, &mut found).await.err();
        // Set once: the prompt and the marks of the answer go by the same messages.
        let _ = j.whole.set(found);
    }
    let answered = own(j).is_some_and(|own| covered(j, own));
    if let Some(mut result) = stopped(j, control, None) {
        if !answered {
            tell(j, &mut result);
        }
        return Ok(bare.finish(j, result, None));
    }
    if answered {
        let mut result = bare.finish(j, json!({"outcome":"clean","messages":[]}), None);
        result["record"]["summary"] =
            json!("The message is answered in its thread already, so no model ran.");
        return Ok(result);
    }
    let read = Read {
        base: base::start(env, j, control).await,
        news: news(j, control).await,
        unsure,
    };
    if let Some(Ok((rows, _))) = &read.news {
        j.reads.rows(rows);
    }
    // The turn has no number of a binding, so there is nothing to prepare.
    if let Some(mut result) = stopped(j, control, None) {
        tell(j, &mut result);
        return Ok(bare.finish(j, result, None));
    }
    let relay = control.bridge.is_some();
    let prompt = prompt::deputy(j, &read, &Limits::read(env), relay);
    let (mut result, run) = bare.run(env, j, prompt, idle, out, control).await;
    read.base.state(env, j, &mut result, &run);
    tell(j, &mut result);
    Ok(bare.finish(j, result, Some(&run)))
}

#[cfg(test)]
#[path = "deputy/tests.rs"]
mod tests;
