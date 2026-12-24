//! A search of the owner's threads, and the messages around a place in one: `req.owner.find`
//! to unit owner, whose result the page shows as it is, less secrets and who a login is.
//! It changes nothing, so it needs no sign-in, as all that the page reads.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures::future::join_all;
use hgl_ai_kit::{
    HubError, Time,
    hub::{Answer as Heard, Draft, nats::MAX_MESSAGE_BYTES},
    way::{Reply, State as Became},
};
use serde_json::{Value, json};

use crate::{
    answer::ENVELOPE_BYTES,
    feed::{LOGIN, leave_out, mask},
    redact::{redact, single_line},
    schema,
    web::App,
};

const REQUEST: &str = "req.owner.find";
const RESULT: &str = "find-result.v1";

/// What unit owner puts where it cut a sentence.
const CUT: char = '\u{2026}';

/// How many places are asked for at a time, to hold hits against their messages.
const AT_ONCE: usize = 8;

/// How many places one search asks for at most. The hits that are left then are not shown.
const MOST: usize = 20;

/// The rows under `name`, none where there are none.
fn rows<'a>(value: &'a mut Value, name: &str) -> impl Iterator<Item = &'a mut Value> {
    let rows = value.get_mut(name).and_then(Value::as_array_mut);
    rows.into_iter().flatten()
}

/// The words of a hit with what stands around them, as they are in its text: without the
/// marks of unit owner where it cut the sentence. `None`: a decision that has no hit.
fn sentence(hit: &Value) -> Option<String> {
    let part = |name: &str| hit[name].as_str().unwrap_or_default();
    let (before, after) = (part("before"), part("after"));
    let before = before.strip_prefix(CUT).unwrap_or(before);
    let after = after.strip_suffix(CUT).unwrap_or(after);
    let found = part("hit");
    (!found.is_empty()).then(|| [before, found, after].concat())
}

/// Whether a hit's sentence, masked, stands in `text`, which was masked whole.
fn stands_in(hit: &Value, text: &str) -> bool {
    sentence(hit).is_none_or(|said| text.contains(&redact(&said)))
}

/// Unit owner cuts a sentence out of its text, and with it a secret whose shape no part has,
/// such as a line of a key. So a sentence is given only as it stands in `text`, which was
/// masked whole. One with a secret in it has no hit to mark. One that does not stand there,
/// or whose text is not known, is left empty.
fn show(hit: &mut Value, text: Option<&str>) {
    let Some(said) = sentence(hit) else {
        return;
    };
    let masked = redact(&said);
    let known = text.is_some_and(|text| text.contains(&masked));
    if known && masked == said {
        return;
    }
    let shown = if known { masked } else { String::new() };
    hit["before"] = shown.into();
    hit["hit"] = "".into();
    hit["after"] = "".into();
}

fn body_of<'a>(messages: &'a Value, id: &str) -> Option<&'a str> {
    let mut messages = messages.as_array()?.iter();
    messages.find(|m| m["id"] == id)?["body"].as_str()
}

/// The messages around one of a thread, each whole, from unit owner. Null where none came.
async fn around(app: &App, thread: &str, message: &str, until: Time) -> Value {
    let place = json!({ "thread": thread, "message": message });
    let heard = app.hub.request(Draft::new(REQUEST, place), until).await;
    let Ok(Heard::Reply(reply)) = heard else {
        return Value::Null;
    };
    let value = Reply::of(&reply.body).and_then(|(_, reply)| reply.value);
    let value = value.filter(|v| schema::accepts(RESULT, v));
    value.map_or(Value::Null, |mut v| v["messages"].take())
}

/// Hold each hit against its whole text ([`show`]): a decision's own line, a message as the
/// thread's document has it, and else as unit owner gives it by `until`, for [`MOST`] places.
async fn check_hits(app: &App, result: &mut Value, until: Time) {
    // The text of each message that the documents do not settle, and those still to ask for.
    let mut texts: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    let mut left = Vec::new();
    for thread in rows(result, "threads") {
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        let doc = app.feed.doc(&format!("doc.owner.thread.{id}"));
        let doc = doc.unwrap_or_default();
        for hit in rows(thread, "hits") {
            let Some(message) = hit["message"].as_str().map(str::to_owned) else {
                let line = hit["decision"]["line"].as_str().map(redact);
                show(hit, line.as_deref());
                continue;
            };
            match body_of(&doc["messages"], &message) {
                Some(text) if stands_in(hit, text) => show(hit, Some(text)),
                // An older message, or one that the document has shortened.
                _ => {
                    let key = (id.clone(), message);
                    if texts.insert(key.clone(), None).is_none() {
                        left.push(key);
                    }
                }
            }
        }
    }
    let mut asks = MOST;
    while !left.is_empty() && asks > 0 && app.hub.clock().now() < until {
        // One of a thread at a time: what comes around it can have the others.
        let mut threads = BTreeSet::new();
        let first = left.iter().filter(|(id, _)| threads.insert(id.clone()));
        let round: Vec<_> = first.take(AT_ONCE.min(asks)).cloned().collect();
        asks -= round.len();
        let places = round
            .iter()
            .map(|(id, message)| around(app, id, message, until));
        let given = join_all(places).await;
        for ((thread, _), messages) in round.iter().zip(&given) {
            for ((id, message), text) in &mut texts {
                if id == thread && text.is_none() {
                    *text = body_of(messages, message).map(redact);
                }
            }
        }
        left.retain(|key| !round.contains(key) && texts[key].is_none());
    }
    for thread in rows(result, "threads") {
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        for hit in rows(thread, "hits") {
            let message = hit["message"].as_str().unwrap_or_default().to_owned();
            if let Some(text) = texts.get(&(id.clone(), message)) {
                show(hit, text.as_deref());
            }
        }
    }
}

/// `POST /api/find`, with the body of the request: a search, or a place in a thread. A page
/// of another site cannot send it, since JSON is not a form's.
pub async fn find(
    State(app): State<Arc<App>>,
    asked: Result<Json<Value>, JsonRejection>,
) -> Response {
    let fail = |status: StatusCode, why: &str| {
        (status, Json(json!({ "error": single_line(why, 300) }))).into_response()
    };
    let body = match asked {
        Ok(Json(body)) => body,
        Err(e) => return fail(e.status(), "This is not a search."),
    };
    if !schema::accepts("req.owner.find.v1", &body) {
        return fail(StatusCode::BAD_REQUEST, "This is not a search.");
    }
    if body.to_string().len() + ENVELOPE_BYTES > MAX_MESSAGE_BYTES {
        let why = "The search is longer than the hub takes. Shorten it.";
        return fail(StatusCode::PAYLOAD_TOO_LARGE, why);
    }
    let until = app.hub.clock().now() + app.live.now().tuning.answer();
    let reply = match app.hub.request(Draft::new(REQUEST, body), until).await {
        Ok(Heard::Reply(reply)) => Reply::of(&reply.body).map(|(_, reply)| reply),
        Ok(Heard::NoAnswer { .. }) => {
            let why = "Unit owner, which searches the threads, did not reply.";
            return fail(StatusCode::GATEWAY_TIMEOUT, why);
        }
        Err(e @ HubError::Denied { .. }) => {
            let why = format!("The console may not search the threads yet. {e}");
            return fail(StatusCode::BAD_GATEWAY, &why);
        }
        Err(e) => {
            let why = format!("The hub did not take the search: {e}");
            return fail(StatusCode::SERVICE_UNAVAILABLE, &why);
        }
    };
    match reply {
        Some(reply) if reply.state == Became::Refused => {
            let why = reply.with_reason().reason.unwrap_or_default();
            fail(StatusCode::CONFLICT, &format!("It was refused: {why}"))
        }
        Some(Reply {
            state: Became::Done,
            value: Some(mut value),
            ..
        }) if schema::accepts(RESULT, &value) => {
            check_hits(&app, &mut value, until).await;
            leave_out(&mut value, LOGIN);
            mask(&mut value);
            Json(value).into_response()
        }
        _ => fail(
            StatusCode::BAD_GATEWAY,
            "The reply of unit owner cannot be read.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(before: &str, hit: &str, after: &str) -> Value {
        json!({ "message": "m-1", "before": before, "hit": hit, "after": after })
    }

    fn shown(mut given: Value, text: Option<&str>) -> [String; 3] {
        show(&mut given, text.map(redact).as_deref());
        ["before", "hit", "after"].map(|part| given[part].as_str().unwrap().to_owned())
    }

    #[test]
    fn a_sentence_is_shown_only_as_its_masked_text_has_it() {
        let key = ["gh", "p_", "0123456789abcdefghij"].concat();
        let text = format!("Every two weeks. Use {key} now.");
        let whole = Some(text.as_str());
        let plain = ["Every ", "two weeks", "."];
        let [before, found, after] = plain;
        assert_eq!(shown(hit(before, found, after), whole), plain);
        let cut = ["\u{2026}ery ", "two", " wee\u{2026}"];
        assert_eq!(shown(hit(cut[0], cut[1], cut[2]), whole), cut);

        // The hit cuts the key: the sentence comes masked.
        let (start, end) = key.split_at(8);
        let given = hit("Use ", start, &format!("{end} now."));
        assert_eq!(shown(given, whole), ["Use [redacted] now.", "", ""]);
        // Its start is beyond what unit owner gives: no shape matches the rest.
        let given = hit("\u{2026}", "defg", "hij now.");
        assert_eq!(shown(given, whole), ["", "", ""]);
        // The text is not known.
        assert_eq!(shown(hit(before, found, after), None), ["", "", ""]);
    }

    #[test]
    fn a_line_of_a_private_key_is_not_shown() {
        let edge = |word: &str| ["-----", word, " PRIVATE KEY-----"].concat();
        let line = "MC4CAQAwBQYDK2VwBCIEIA";
        let text = format!("Here:\n{}\n{line}\n{}\n", edge("BEGIN"), edge("END"));
        let given = hit("MC4", "C", &line[4..]);
        assert_eq!(shown(given, Some(&text)), ["", "", ""]);
    }

    #[test]
    fn a_decision_without_a_hit_stays_as_it_is() {
        let decision = json!({ "decision": { "line": "Weekly." } });
        let mut given = decision.clone();
        show(&mut given, None);
        assert_eq!(given, decision);
    }
}
