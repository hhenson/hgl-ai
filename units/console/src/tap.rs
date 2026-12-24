//! The owner's tap on a proposal's card: `accept`, `decline`, or the taking back of a rule, by
//! `req.owner.answer.v2` to unit owner. That unit checks it, does the act and records both.
//!
//! The page says what the card had when it was tapped. Where the record has something else by
//! now, nothing is sent, so nobody lets through what they have not seen.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hgl_ai_kit::{Hub, HubError, clock::utc_stamp, hub::Draft};
use serde::Deserialize;
use serde_json::{Value, json};
use webauthn_rs::prelude::PublicKeyCredential;

use crate::{
    answer::{By, RECORDED, REQUEST, Told, Words, ask},
    feed, schema, signin,
    web::App,
};

const NO_TAP: &str = "Nothing was done: this is not a tap on a card";
const CHANGED: &str = "Nothing was done: the card has changed since you saw it. Look at it again.";
const TOUCH: &str = "Nothing was done: this changes what the deputy may do, so it needs a new \
                     touch of your passkey.";

#[derive(Clone, Copy, PartialEq)]
enum What {
    Accept,
    Decline,
    /// The key of a rule gets the value that it had before.
    Back,
}

/// What the page sends.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tap {
    /// The card's `sentence` and `shows` as they were tapped.
    seen: Value,
    #[serde(default)]
    touch: Option<Touch>,
}

/// The passkey's answer to `signin`'s challenge for a new touch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Touch {
    started: String,
    credential: PublicKeyCredential,
}

fn is_thread(id: &str) -> bool {
    let rest = id.strip_prefix("q-").or_else(|| id.strip_prefix("c-"));
    rest.is_some_and(|r| r.len() == 8 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The proposal `id` of a thread's record.
fn find<'a>(thread: &'a Value, id: &str) -> Option<&'a Value> {
    thread["proposals"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == id)
}

fn is_rule(p: &Value) -> bool {
    p["act"] == "rule" || p["act"] == "way"
}

/// Whether it changes the table of what the deputy may do. Page 9, "Fixed in code".
fn is_of_powers(p: &Value) -> bool {
    [&p["request"]["body"]["key"], &p["shows"]["key"]]
        .into_iter()
        .filter_map(Value::as_str)
        .any(|key| key == "powers" || key.starts_with("powers."))
}

const RULES: &str = "doc.rules.rules";

/// What `key` has in the rules, found as unit rules finds it: null where it is not set.
fn value_of<'a>(rules: &'a Value, key: &str) -> &'a Value {
    let Some((section, sub)) = key.split_once('.') else {
        return &rules[key];
    };
    if section == "dispatch_hold" {
        let mut holds = rules[section]["holds"].as_array().into_iter().flatten();
        return holds
            .find(|hold| hold["id"].as_u64().is_some_and(|id| id.to_string() == sub))
            .unwrap_or(&Value::Null);
    }
    let shape = &schema::of("doc.rules.v2")["properties"][section];
    // The name of an entry can have a dot itself.
    match sub.split_once('.') {
        Some((field, name)) if shape.get("additionalProperties").is_none() => {
            &rules[section][field][name]
        }
        _ => &rules[section][sub],
    }
}

/// Have `request` count only while its key still has what the card says that it was given.
/// `Err`: the value that it has now. The revision goes along, so a change between this look
/// and the write is refused by unit rules, and so is a second tap.
async fn only_as_set(
    hub: &dyn Hub,
    p: &Value,
    request: &mut Value,
) -> Result<Result<(), Value>, HubError> {
    let doc = hub.doc_get(RULES).await?;
    let (rules, revision) = doc.map_or((Value::Null, 0), |d| (d.value, d.revision.0));
    let has = value_of(&rules, p["shows"]["key"].as_str().unwrap_or_default());
    if !schema::same(has, &p["shows"]["then"]) {
        return Ok(Err(has.clone()));
    }
    request["body"]["if_revision"] = json!(revision);
    Ok(Ok(()))
}

/// A value of a rule in a sentence.
fn said_short(v: &Value) -> String {
    if v.is_null() {
        return "not set".into();
    }
    let text = v.to_string().replace('"', "");
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The request that gives a rule's key its earlier value, never a revert of the whole.
fn taking_back(p: &Value, thread: &str) -> Option<Value> {
    let shows = p["shows"].as_object()?;
    let (key, before) = (shows.get("key")?, shows.get("now")?);
    shows.get("then")?;
    let id = p["id"].as_str()?;
    (is_rule(p) && p["state"] == "done").then(|| {
        json!({ "kind": "req.rules.set", "body": {
            "key": key, "value": before, "reason": format!("The owner took back {id}"),
            "by": "owner", "thread": thread,
        } })
    })
}

/// `POST /api/threads/{id}/proposals/{proposal}/{accept, decline or back}`. Each try has an id
/// of its own, and a second never counts twice: unit owner takes one tap on a proposal, and a
/// rule is taken back only while it has what the proposal gave it.
pub async fn tap(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path((id, proposal, what)): Path<(String, String, String)>,
    said: Result<Json<Tap>, JsonRejection>,
) -> Response {
    let fail = |status, why: &str| Told::of(status, why).into_response();
    let by = match By::of(&app, &headers) {
        Ok(by) => by,
        Err(told) => return told.into_response(),
    };
    let what = match what.as_str() {
        "accept" => What::Accept,
        "decline" => What::Decline,
        "back" => What::Back,
        _ => return fail(StatusCode::NOT_FOUND, NO_TAP),
    };
    let said = match said {
        Ok(Json(said)) if is_thread(&id) => said,
        Ok(_) => return fail(StatusCode::BAD_REQUEST, NO_TAP),
        Err(e) => return fail(e.status(), NO_TAP),
    };

    // As the hub has it now: the page can be behind, and what it has is masked.
    let (thread, shown) = match feed::thread(app.hub.as_ref(), &id).await {
        Ok(Some(found)) => found,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "Nothing was done: no such thread"),
        Err(e) => {
            let why = format!("Nothing was done: the card cannot be read again. {e}");
            return fail(StatusCode::SERVICE_UNAVAILABLE, &why);
        }
    };
    let (Some(p), Some(card)) = (find(&thread, &proposal), find(&shown, &proposal)) else {
        let why = "Nothing was done: the record no longer has this proposal";
        return fail(StatusCode::CONFLICT, why);
    };
    let mut back = match what {
        What::Back => match taking_back(p, &id) {
            Some(request) => Some(request),
            None => {
                let why = "Nothing was done: this cannot be taken back here";
                return fail(StatusCode::CONFLICT, why);
            }
        },
        _ if p["state"] != "waiting" => {
            let state = p["state"].as_str().unwrap_or_default();
            let why = format!("Nothing was done: it no longer waits for a tap. It is {state}.");
            return fail(StatusCode::CONFLICT, &why);
        }
        _ => None,
    };
    if ["sentence", "shows"]
        .iter()
        .any(|part| !schema::same(&said.seen[*part], &card[*part]))
    {
        return fail(StatusCode::CONFLICT, CHANGED);
    }
    if let Some(request) = &mut back {
        match only_as_set(app.hub.as_ref(), p, request).await {
            Ok(Ok(())) => {}
            Ok(Err(has)) => {
                let why = format!(
                    "Nothing was done: the rule was changed since. It is {} now, and this card \
                     had made it {}.",
                    said_short(&has),
                    said_short(&p["shows"]["then"])
                );
                return fail(StatusCode::CONFLICT, &why);
            }
            Err(e) => {
                let why = format!("Nothing was done: the rules cannot be read. {e}");
                return fail(StatusCode::SERVICE_UNAVAILABLE, &why);
            }
        }
    }

    let mut body = json!({
        "id": id, "user": by.user, "handle": by.handle, "session": by.session.name(),
    });
    match (what, back) {
        (What::Back, request) => {
            body["type"] = json!("act");
            body["act"] = p["act"].clone();
            body["request"] = request.into();
        }
        (What::Decline, _) => {
            body["type"] = json!("decline");
            body["proposal"] = json!(proposal);
        }
        (What::Accept, _) => {
            body["type"] = json!("accept");
            body["proposal"] = json!(proposal);
            if is_rule(p) && p["shows"]["key"].is_string() {
                body["shown"] = p["shows"]["now"].clone();
            }
        }
    }
    match said.touch {
        Some(Touch {
            started,
            credential,
        }) => match (app.auth).touch_finish(&by.session, &started, &credential) {
            Ok(at) => body["touched_at"] = json!(utc_stamp(at)),
            Err(e) => return signin::json_auth_error(e),
        },
        None if what != What::Decline && is_of_powers(p) => {
            return fail(StatusCode::FORBIDDEN, TOUCH);
        }
        None => {}
    }
    if !schema::accepts("req.owner.answer.v2", &body) {
        return fail(StatusCode::BAD_REQUEST, NO_TAP);
    }
    let words = Words {
        it: "your tap",
        again: "If this card stays as it is, tap again.",
        ..RECORDED
    };
    match ask(&app, Draft::new(REQUEST, body).v(2), &words).await {
        Ok(()) => {
            tracing::info!(thread = id, proposal, by = by.handle, "a tap is recorded");
            Json(json!({})).into_response()
        }
        Err(told) => told.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_found_as_unit_rules_finds_it() {
        let rules = json!({
            "tasks_in_hand": 8,
            "powers": { "task": { "asked": "tap" } },
            "fleet": { "open_prs": { "a.b": 3 } },
            "pins": { "x.y": { "by": "deploy" } },
            "dispatch_hold": { "next": 8, "holds": [{ "id": 7, "by": "owner" }] },
        });
        for (key, value) in [
            ("tasks_in_hand", json!(8)),
            ("powers.task", json!({ "asked": "tap" })),
            ("powers.land", Value::Null),
            ("fleet.open_prs.a.b", json!(3)),
            ("pins.x.y", json!({ "by": "deploy" })),
            ("dispatch_hold.7", json!({ "id": 7, "by": "owner" })),
            ("dispatch_hold.6", Value::Null),
            ("ways.short", Value::Null),
        ] {
            assert_eq!(value_of(&rules, key), &value, "{key}");
        }
    }
}
