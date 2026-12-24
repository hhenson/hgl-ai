//! `hgl-ai thread since`: what the threads say was decided, changed and said since a time,
//! in short lines (design/v3/9-chat.md, "Two peers, one record"). It is read from the
//! records, since `req.owner.find` has neither the changes nor the proposals.
//!
//! **The time.** A list goes up to the second in which it is asked, without that second, and
//! says so in `to`. The next one begins there, so nothing comes twice and nothing between.

use chrono::Duration;
use hgl_ai_kit::{Hub, clock::utc_stamp, command::Done};
use serde_json::{Value, json};

use crate::{
    model::{Act, Change, Proposal, Thread, decision_line, signed},
    store, text,
};

/// How far back a list goes that names no time.
const BACK_HOURS: i64 = 24;

/// The list from `from` on, of at most `most` lines.
pub async fn since(hub: &dyn Hub, from: Option<&str>, most: usize) -> store::Result<Done> {
    // Before the threads are read: what is written meanwhile is the next list's.
    let now = hub.clock().now();
    let from = from.map_or_else(
        || utc_stamp(now - Duration::hours(BACK_HOURS)),
        str::to_owned,
    );
    let (threads, bad) = store::list(hub).await?;
    if let Some(first) = bad.first() {
        tracing::warn!("{} threads cannot be read, first: {first}", bad.len());
    }
    Ok(listed(&threads, &from, &utc_stamp(now), most))
}

fn listed(threads: &[Thread], from: &str, to: &str, most: usize) -> Done {
    // The open cards first, however old: the bound leaves them out last.
    let mut lines: Vec<String> = threads.iter().flat_map(cards).collect();
    let mut news: Vec<(&str, String)> = threads.iter().flat_map(|t| news(t, from, to)).collect();
    news.sort_by(|(a, _), (b, _)| b.cmp(a));
    lines.extend(news.into_iter().map(|(_, line)| line));
    let more = lines.len().saturating_sub(most);
    lines.truncate(most);
    // Others' words.
    let lines: Vec<String> = lines.iter().map(|l| text::plain(l, false)).collect();
    let mut said: String = lines.iter().map(|l| format!("{l}\n")).collect();
    if more > 0 {
        said.push_str(&format!("{more} more: hgl-ai thread find --from {from}\n"));
    }
    let value = json!({ "from": from, "to": to, "lines": lines, "more": more });
    Done::new(value, said)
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
fn news<'a>(t: &'a Thread, from: &str, to: &str) -> Vec<(&'a str, String)> {
    let within = |at: &str| from <= at && at < to;
    let said: Vec<_> = t.messages.iter().filter(|m| within(&m.at)).collect();
    let mut news: Vec<(&'a str, String)> = Vec::new();
    for d in &t.decisions {
        // Its message alone has the time of a correction.
        let corrected = format!("Decision {} corrected: ", d.id);
        let corrected = said.iter().rfind(|m| m.body.starts_with(&corrected));
        let struck = d.struck_at.as_deref().filter(|at| within(at));
        let made = Some(d.at.as_str()).filter(|at| within(at));
        if let Some(at) = struck.or(corrected.map(|m| m.at.as_str())).or(made) {
            news.push((at, format!("decision {}/{}", t.id, d.shown())));
        }
    }
    for c in t.changes.iter().filter(|c| within(&c.at)) {
        let short = Change {
            what: decision_line(&c.what),
            ..c.clone()
        };
        let line = format!("change {}/{}, {}", t.id, c.id, short.shown());
        news.push((&c.at, line));
    }
    // The words of a day's terminal are not the chat's.
    if t.day.is_some() || said.is_empty() && !within(&t.updated_at) {
        return news;
    }
    let begun = if within(&t.created_at) { "new, " } else { "" };
    let (at, what) = match said.last() {
        Some(last) => {
            let (n, by) = (said.len(), last.signature());
            (&last.at, format!("messages: {n}, the last from {by}"))
        }
        None => (&t.updated_at, signed("changed", &t.updated_at)),
    };
    let title = decision_line(&t.title);
    news.push((
        at,
        format!("thread {}, {begun}{}, {what}: {title}", t.id, t.state),
    ));
    news
}
