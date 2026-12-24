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
use hgl_ai_kit::{clock::utc_stamp, hub::Draft};
use serde::Deserialize;
use serde_json::{Value, json};
use webauthn_rs::prelude::PublicKeyCredential;

use crate::{
    answer::{By, REQUEST, Told, Words, ask},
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

/// The request that gives a rule's key its earlier value, never a revert of the whole.
fn taking_back(p: &Value, thread: &str) -> Option<Value> {
    let shows = p["shows"].as_object()?;
    let (key, before) = (shows.get("key")?, shows.get("now")?);
    let id = p["id"].as_str()?;
    (is_rule(p) && p["state"] == "done").then(|| {
        json!({ "kind": "req.rules.set", "body": {
            "key": key, "value": before, "reason": format!("The owner took back {id}"),
            "by": "owner", "thread": thread,
        } })
    })
}

/// `POST /api/threads/{id}/proposals/{proposal}/{accept, decline or back}`. Each try has an id
/// of its own: unit owner takes one tap on a proposal, so a second never counts twice.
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
    let back = match what {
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
    };
    match ask(&app, Draft::new(REQUEST, body).v(2), &words).await {
        Ok(()) => {
            tracing::info!(thread = id, proposal, by = by.handle, "a tap is recorded");
            Json(json!({})).into_response()
        }
        Err(told) => told.into_response(),
    }
}
